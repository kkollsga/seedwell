//! On-demand folders for the hosts (SPEC §7G.11): the items a File Provider extension (Mac) or a Cloud Files sync root
//! (Windows) shows, what it asks for (fetch, keep, free) and the user's changes it reports, by item identifier as those
//! systems name items. The rules are the core's (`seedwell_sync::ondemand`, `seedwell_sync_net`); this is the shape for hosts,
//! and a mock for design work and app tests.

use std::collections::BTreeMap;
use std::time::Duration;

use seedwell_sync::ondemand::{Item, ItemState, ROOT_ID};
use seedwell_sync_proto::model::FileKind;

use super::{CoreError, MockSync, RealSync, SyncFolder, SyncHandle, failed, folder_id, folder_of, folder_path, lock, sync_err};
use crate::Core;

/// What an item is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncItemKind {
    File,
    Dir,
    Symlink,
}

/// Where an item's content is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncItemState {
    /// Not on this computer; opening it fetches it.
    OnlineOnly,
    /// Asked for (or kept here) and on its way.
    Downloading,
    /// Here, and on another device too.
    Downloaded,
    /// Here only (a change no other device holds yet): it cannot be freed until one does.
    ModifiedHere,
    /// No device has this version any more (it was renamed while another device changed it under its old name): a
    /// fetch fails with that; the user can delete or rename it; it becomes fetchable if a device announces it held.
    Unavailable,
}

/// One item of an on-demand folder.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncItem {
    /// Stable across renames and moves; `root` is the folder.
    pub id: String,
    /// The parent's identifier (`root` at the top; the root's is itself).
    pub parent_id: String,
    /// The path in the folder (`/` between names; empty for the root).
    pub path: String,
    pub name: String,
    pub kind: SyncItemKind,
    pub size: u64,
    /// Modification time, Unix nanoseconds.
    pub mtime_ns: i64,
    pub state: SyncItemState,
    /// Kept on this computer (pinned, or below a pinned folder).
    pub pinned: bool,
    /// Changes exactly when the content does (File Provider's content version).
    pub content_version: String,
    /// Changes whenever the version does (File Provider's metadata version).
    pub metadata_version: String,
    pub exec: bool,
    /// A link's target.
    pub symlink_target: Option<String>,
    /// A conflict copy: the path it is a conflict of.
    pub conflict_of: Option<String>,
    /// A folder kept in place (Windows): the item's content is in its placeholder, and the core keeps no copy of it.
    /// False for content still in the core's cache (the host fills the placeholder from it, then `sync_hydrated`), and
    /// always on the Mac.
    #[uniffi(default = false)]
    pub in_place: bool,
}

/// A page of a folder's children.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncItemPage {
    pub items: Vec<SyncItem>,
    /// Pass back for the next page; `None` on the last.
    pub next: Option<String>,
}

/// What changed since an anchor (File Provider's sync anchor).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncChangePage {
    /// New or changed, as they are now.
    pub items: Vec<SyncItem>,
    /// Identifiers of deleted items.
    pub deleted: Vec<String>,
    /// Ask from here next time.
    pub anchor: u64,
    /// More follow: ask again from `anchor`.
    pub more: bool,
}

/// What freeing space did.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SyncEvicted {
    pub files: u64,
    pub bytes: u64,
    /// Kept: pinned, or no other device that has it is connected.
    pub kept: u64,
    /// The files kept, and why (`error` is the reason, for the host to show: the system's own eviction is refused).
    pub kept_why: Vec<SyncFailed>,
    /// Files that could not be freed (open elsewhere, say): they stay downloaded.
    pub failed: Vec<SyncFailed>,
}

/// An item a change could not touch, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SyncFailed {
    /// Its path in the folder.
    pub path: String,
    pub error: String,
}

/// What deleting an item did.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SyncDeleted {
    /// Items deleted, on every device.
    pub deleted: u64,
    /// This computer is a read-only member: nothing was deleted, the content was freed instead (as `sync_evict`); the
    /// items stay, online only. The host puts the item back: on the Mac the delete is answered `deletionRejected` (it
    /// comes back dataless); on Windows the delete fails and the files are dehydrated.
    pub freed: Option<SyncEvicted>,
    /// Items that could not be removed (open elsewhere, say): they stay, and so do the folders above them.
    pub failed: Vec<SyncFailed>,
}

fn failed_of(f: Vec<(String, String)>) -> Vec<SyncFailed> {
    f.into_iter().map(|(path, error)| SyncFailed { path, error }).collect()
}

fn evicted_of(e: seedwell_sync::ondemand::Evicted) -> SyncEvicted {
    SyncEvicted { files: e.files, bytes: e.bytes, kept: e.kept, kept_why: failed_of(e.kept_why), failed: failed_of(e.failed) }
}

/// What an item's placeholder holds against the core's record (`sync_local_change`), for a folder kept in place.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncLocalChange {
    /// The item's content as the core records it: nothing to report.
    Unchanged,
    /// The user changed it: report it with `sync_modify_item` (`contents`: the placeholder's path, `base_version`:
    /// this; `None` makes it a conflict copy where something else is now, so nothing is overwritten), then fill it in
    /// with `sync_hydrated` for the item that call returns.
    Modified { base: Option<String> },
    /// An earlier version, or content this computer let go of, unchanged since: dehydrate it (and fill it again when
    /// the item is wanted: downloaded, downloading or pinned). Also the user's edit once `sync_modify_item` wrote it as
    /// a conflict copy (the item had moved on): recorded there, so it is never Modified again, and the feed names the
    /// item again so the host lets go of it. Never for a placeholder the core reads the version at the name from (the
    /// only copy here: its refill would have no source), whatever was recorded of it since
    /// (docs/build-71-unhashed-conflicts.md). Windows: that placeholder is not in sync (the user wrote to it), so the
    /// dehydrate marks it in sync first, guarded by the file's last write and size noted before this call and an open
    /// check (CloudHost.Update).
    Stale,
}

/// An item's state in the file manager's words (Windows: Explorer's custom state column, its label and tooltip).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncStateText {
    pub label: String,
    pub tooltip: String,
}

/// Why an on-demand call failed, typed for a host that acts on it (`CoreError::OnDemand`): Windows answers a Cloud
/// Files callback with the matching status, and asks `Notices::sync_ondemand_notice` whether the user is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum SyncErrorKind {
    /// No such item (any more).
    NoItem,
    /// The folder is not on demand.
    NotOnDemand,
    /// The folder is no longer synced here.
    Gone,
    /// Folder sync is not running (yet).
    NotRunning,
    /// The anchor is from before the folder's index was made anew: list everything again.
    AnchorExpired,
    /// No device has this version right now.
    Unavailable,
    /// A fetch waited and the content is not here yet (no device that has it is connected).
    NotHereYet,
    /// Something changed since the host saw it (a newer version arrived; a placeholder holds something else).
    Changed,
    /// A name the folder does not sync (SPEC §7G.2: Seedwell's built-in list, the folder's `.seedwellignore`, this
    /// device's own patterns), as a full folder would not: the message says which line, for the host's log. From
    /// `sync_create_item`: nothing was taken, nothing is sent to other devices; the host leaves the file or folder as an
    /// ordinary one of this computer (Windows: not made a placeholder; the Mac answers `excludedFromSync`). From
    /// `sync_modify_item` (a rename or move onto such a name): the item left the folder, deleted on every device as a
    /// full folder sees a file renamed so, and its content (here: the core checked) stays the host's ordinary file; the
    /// host lets the rename happen and no longer counts the file as the item (Windows: takes the placeholder at the new
    /// name back to a plain file; the Mac answers `excludedFromSync`). Also from a write of new content at such a name.
    Ignored,
    /// A rename or move onto a name the folder does not sync, of an item whose content is not all on this computer
    /// (online only): nothing changed. The file would be this computer's alone, so its content must be here first:
    /// Windows refuses the rename (`sync_ondemand_notice` says why); the Mac answers `excludedFromSync`, and the system
    /// downloads the item, then deletes it with `deleteItem`.
    IgnoredNotHere,
    /// The host's file is busy for now: another program holds it (Windows: a sharing or lock violation), or it changed
    /// during every copy the core made of it (a save in progress). The same call a moment later may work, so this is
    /// the one kind a host tries again by itself (bounded, a short wait between); every other error fails at once.
    /// From `sync_create_item`, `sync_modify_item` and `sync_local_change` with the user's file. Windows: the watcher
    /// offers the file again; a callback answers `STATUS_CLOUD_FILE_IN_USE`. The Mac's File Provider: `cannotSynchronize`
    /// (the system tries again later). No notice: the user has nothing to do.
    Busy,
}

/// Why a path is a name an on-demand folder does not sync (`sync_ignored`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncIgnored {
    /// The reason, for the host's log: "it matches “~$*” in Seedwell's built-in list".
    pub reason: String,
    /// It does not keep a folder another device deleted (OS metadata, a `(?d)` line): when the feed deletes a folder
    /// that holds such an ordinary file of this computer, the host deletes the file with it; one that is not
    /// deletable keeps the folder, as in a full folder (SPEC §7G.2).
    pub deletable: bool,
}

impl OdKind {
    /// The kind a host is told; `None` for anything else (the words say what).
    pub fn public(self) -> Option<SyncErrorKind> {
        Some(match self {
            OdKind::NoItem => SyncErrorKind::NoItem,
            OdKind::NotOnDemand => SyncErrorKind::NotOnDemand,
            OdKind::Gone => SyncErrorKind::Gone,
            OdKind::NotRunning => SyncErrorKind::NotRunning,
            OdKind::AnchorExpired => SyncErrorKind::AnchorExpired,
            OdKind::Unavailable => SyncErrorKind::Unavailable,
            OdKind::NotHereYet => SyncErrorKind::NotHereYet,
            OdKind::Changed => SyncErrorKind::Changed,
            OdKind::Ignored => SyncErrorKind::Ignored,
            OdKind::IgnoredNotHere => SyncErrorKind::IgnoredNotHere,
            OdKind::Busy => SyncErrorKind::Busy,
            OdKind::Other => return None,
        })
    }
}

/// The words of an item's state (`pinned`: kept on this computer), for a file manager that shows its own column
/// (Windows: Explorer's state column; the cloud, outlined and solid checks are Explorer's own).
#[uniffi::export]
pub fn sync_item_state_text(state: SyncItemState, pinned: bool) -> SyncStateText {
    let (label, tooltip): (&str, String) = match state {
        SyncItemState::OnlineOnly => ("Online only", concat!("Not on this ", seedwell_platform::computer!(), ": opening it downloads it from a device that has it.").into()),
        SyncItemState::Downloading => ("Downloading", concat!("On its way to this ", seedwell_platform::computer!(), ".").into()),
        SyncItemState::Downloaded if pinned => {
            ("Always kept here", concat!("Kept on this ", seedwell_platform::computer!(), ", and on another device too. Its space is not freed until you stop keeping it.").into())
        }
        SyncItemState::Downloaded => ("On this device", concat!("On this ", seedwell_platform::computer!(), ", and on another device too. Free up space to make it online only.").into()),
        SyncItemState::ModifiedHere => (
            "Only here",
            concat!("Changed on this ", seedwell_platform::computer!(), ", and no other device has this version yet: its space can't be freed until one does.").into(),
        ),
        SyncItemState::Unavailable => (
            "Unavailable",
            "No device has this version right now. It opens again once a device that has it connects; you can delete or rename it meanwhile.".into(),
        ),
    };
    SyncStateText { label: label.into(), tooltip }
}

/// A fetch: the item, and where its content is once it is here.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncFetch {
    pub item: SyncItem,
    /// The content on this computer (the host copies it into place; a clone on APFS), once it is here.
    pub local_path: Option<String>,
    /// Bytes here so far, and the file's size.
    pub done: u64,
    pub total: u64,
    /// A folder's files no device can give right now (not waited for).
    pub unavailable: Vec<String>,
    /// Still on its way: the connected devices it is coming from, by name (`None` once here, and while devices may
    /// still be connecting). For the host's log; the host waits by calling again, and keeps no timer of its own: a
    /// fetch that cannot get further fails with `SyncErrorKind::NotHereYet` (SPEC §7G.11).
    #[uniffi(default = None)]
    pub waiting_for: Option<String>,
}

fn kind_of(k: FileKind) -> SyncItemKind {
    match k {
        FileKind::File => SyncItemKind::File,
        FileKind::Dir => SyncItemKind::Dir,
        FileKind::Symlink => SyncItemKind::Symlink,
    }
}

fn state_of(s: ItemState) -> SyncItemState {
    match s {
        ItemState::OnlineOnly => SyncItemState::OnlineOnly,
        ItemState::Downloading => SyncItemState::Downloading,
        ItemState::Downloaded => SyncItemState::Downloaded,
        ItemState::ModifiedHere => SyncItemState::ModifiedHere,
        ItemState::Unavailable => SyncItemState::Unavailable,
    }
}

pub(crate) fn item_of(i: &Item) -> SyncItem {
    SyncItem {
        id: i.id.clone(),
        parent_id: i.parent_id.clone(),
        path: i.path.clone(),
        name: i.name.clone(),
        kind: kind_of(i.kind),
        size: i.size,
        mtime_ns: i.mtime_ns,
        state: state_of(i.state),
        pinned: i.pinned,
        content_version: i.content_version.clone(),
        metadata_version: i.metadata_version.clone(),
        exec: i.exec,
        symlink_target: (!i.symlink_target.is_empty()).then(|| i.symlink_target.clone()),
        conflict_of: i.conflict_of.clone(),
        in_place: false,
    }
}

/// [`item_of`], with whether its content is in its placeholder (a folder kept in place).
fn item_in(h: &SyncHandle, fid: &seedwell_sync_proto::ids::FolderId, i: &Item) -> SyncItem {
    let mut s = item_of(i);
    s.in_place = h.od_held_in_place(fid, &i.path);
    s
}

/// The error of an on-demand call on a folder that is not on demand.
pub(crate) const NOT_ON_DEMAND: &str = "This folder is not on demand.";
/// How the error of an item that is not there (any more) starts.
pub(crate) const NO_ITEM: &str = "No item ";

/// Why an on-demand call failed, typed for a host that acts on it (the File Provider server): never read from text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OdKind {
    /// No such item (any more).
    NoItem,
    /// The folder is not on demand.
    NotOnDemand,
    /// The folder is no longer synced here.
    Gone,
    /// Folder sync is not running (yet).
    NotRunning,
    /// The anchor is from before the folder's index was made anew.
    AnchorExpired,
    /// No device has this version right now.
    Unavailable,
    /// A fetch waited and the content is not here yet.
    NotHereYet,
    /// Something changed since the host saw it (a folder deleted with an older version).
    Changed,
    /// A name the folder does not sync ([`SyncErrorKind::Ignored`]).
    Ignored,
    /// A rename onto such a name of content not here ([`SyncErrorKind::IgnoredNotHere`]).
    IgnoredNotHere,
    /// The host's file is busy for now ([`SyncErrorKind::Busy`]).
    Busy,
    /// Anything else (the words say what).
    Other,
}

/// An on-demand call's error: its kind, and the error the app shows.
#[derive(Debug)]
pub struct OdError {
    pub kind: OdKind,
    pub error: CoreError,
}

impl From<CoreError> for OdError {
    fn from(error: CoreError) -> OdError {
        OdError { kind: OdKind::Other, error }
    }
}

impl From<OdError> for CoreError {
    /// Typed for the host when the kind says something (`CoreError::OnDemand`), the words unchanged.
    fn from(e: OdError) -> CoreError {
        match e.kind.public() {
            Some(kind) => CoreError::OnDemand { kind, message: e.error.to_string() },
            None => e.error,
        }
    }
}

impl std::fmt::Display for OdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// The service's error, with its kind.
pub(crate) fn od_err(e: seedwell_sync_net::SyncError) -> OdError {
    use seedwell_sync_net::{OnDemandError as E, SyncError};
    let kind = match &e {
        SyncError::NotFound => OdKind::Gone,
        SyncError::OnDemand(E::NotOnDemand, _) => OdKind::NotOnDemand,
        SyncError::OnDemand(E::NoItem, _) => OdKind::NoItem,
        SyncError::OnDemand(E::AnchorExpired, _) => OdKind::AnchorExpired,
        SyncError::OnDemand(E::Unavailable, _) => OdKind::Unavailable,
        SyncError::OnDemand(E::NotHereYet, _) => OdKind::NotHereYet,
        SyncError::OnDemand(E::Changed, _) => OdKind::Changed,
        SyncError::OnDemand(E::Ignored, _) => OdKind::Ignored,
        SyncError::OnDemand(E::IgnoredNotHere, _) => OdKind::IgnoredNotHere,
        // Held by another program, or changing while copied: the one error a host tries again.
        SyncError::Io(e) if seedwell_platform::fs::is_busy(e) => OdKind::Busy,
        SyncError::Invalid(_) | SyncError::Io(_) => OdKind::Other,
    };
    OdError { kind, error: sync_err(e) }
}

/// Folder sync not running (yet): the handle's error.
fn not_running(error: CoreError) -> OdError {
    OdError { kind: OdKind::NotRunning, error }
}

pub(crate) fn not_on_demand() -> OdError {
    OdError { kind: OdKind::NotOnDemand, error: failed(NOT_ON_DEMAND) }
}

fn no_item(id: &str) -> OdError {
    OdError { kind: OdKind::NoItem, error: failed(format!("{NO_ITEM}{id} in this folder (it was deleted or moved away).")) }
}

/// A name the host gives for a new item: one path component.
fn check_name(name: &str) -> Result<(), CoreError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(failed(format!("“{name}” cannot be a name here.")));
    }
    Ok(())
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

// ------------------------------------------------------------------------------------------ the real service

impl RealSync {
    fn item_path(&self, h: &SyncHandle, fid: &seedwell_sync_proto::ids::FolderId, id: &str) -> Result<String, OdError> {
        if id == ROOT_ID {
            return Ok(String::new());
        }
        h.od_item(fid, id).map_err(od_err)?.map(|i| i.path).ok_or_else(|| no_item(id))
    }

    fn item_now(&self, h: &SyncHandle, fid: &seedwell_sync_proto::ids::FolderId, path: &str) -> Result<SyncItem, OdError> {
        h.od_item_at(fid, path).map_err(od_err)?.map(|i| item_in(h, fid, &i)).ok_or_else(|| no_item(path))
    }

    pub(super) fn od_set_mode(&self, id: &str, on: bool, path: Option<&str>) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let place = path.filter(|p| !p.trim().is_empty()).map(|p| folder_path(p, "the location").map_err(super::api_err)).transpose()?;
        // Freeing the local copies is refused while a torrent uses files in the folder.
        let f = if on { self.rt.block_on(h.free_local_copies(&folder_id(id)?, place)) } else { self.rt.block_on(h.set_on_demand(&folder_id(id)?, false, place)) }
            .map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    pub(super) fn od_set_files_on_demand(&self, id: &str, on: bool, path: Option<&str>) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let place = path.filter(|p| !p.trim().is_empty()).map(|p| folder_path(p, "the location").map_err(super::api_err)).transpose()?;
        let f = self.rt.block_on(h.set_files_on_demand(&folder_id(id)?, on, place)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    pub(super) fn od_join(&self, link: &str, place: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let p = std::path::PathBuf::from(place);
        if !p.is_absolute() {
            return Err(failed("The place of an on-demand folder is an absolute path."));
        }
        let f = self.rt.block_on(h.join_folder_on_demand(link, p)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    pub(super) fn od_item(&self, id: &str, item: &str) -> Result<Option<SyncItem>, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        Ok(h.od_item(&fid, item).map_err(od_err)?.map(|i| item_in(&h, &fid, &i)))
    }

    pub(super) fn od_children(&self, id: &str, item: &str, cursor: Option<&str>, limit: u32) -> Result<SyncItemPage, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let page = h.od_children(&fid, item, cursor, limit.clamp(1, 1000) as usize).map_err(od_err)?.ok_or_else(|| no_item(item))?;
        Ok(SyncItemPage { items: page.items.iter().map(|i| item_in(&h, &fid, i)).collect(), next: page.next })
    }

    pub(super) fn od_changes(&self, id: &str, anchor: u64, limit: u32) -> Result<SyncChangePage, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let p = h.od_changes(&fid, anchor, limit.clamp(1, 1000) as usize).map_err(od_err)?;
        Ok(SyncChangePage { items: p.items.iter().map(|i| item_in(&h, &fid, i)).collect(), deleted: p.deleted, anchor: p.anchor, more: p.more })
    }

    pub(super) fn od_anchor(&self, id: &str) -> Result<u64, OdError> {
        self.handle().map_err(not_running)?.od_anchor(&folder_id(id)?).map_err(od_err)
    }

    pub(super) fn od_fetch(&self, id: &str, item: &str, wait_ms: u64) -> Result<SyncFetch, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        let mut unavailable = Vec::new();
        let mut waiting_for = None;
        if wait_ms == 0 {
            self.rt.block_on(h.od_request(&fid, &path)).map_err(od_err)?;
        } else {
            // Given up (no device that has it is connected, or none of it came for a while): NotHereYet.
            match self.rt.block_on(h.od_fetch_wait(&fid, &path, Duration::from_millis(wait_ms))).map_err(od_err)? {
                seedwell_sync_net::service::FetchWait::Here(done) => unavailable = done.unavailable,
                seedwell_sync_net::service::FetchWait::Coming { from, unavailable: u } => {
                    unavailable = u;
                    waiting_for = (!from.is_empty()).then(|| from.join(", "));
                }
            }
        }
        let now = self.item_now(&h, &fid, &path)?;
        let pr = if now.kind == SyncItemKind::File { h.od_progress(&fid, &path).map_err(od_err)? } else { Default::default() };
        let here = now.kind != SyncItemKind::File || pr.here;
        // Kept in place and in its placeholder already: there is nothing in the cache to hand over.
        let local_path = (here && !now.in_place).then(|| h.od_cache_path(&fid, &path).ok()).flatten().map(|p| p.display().to_string());
        if local_path.is_some() && now.kind == SyncItemKind::File {
            h.od_hand(&fid, &path);
        }
        let waiting_for = waiting_for.filter(|_| local_path.is_none());
        Ok(SyncFetch { item: now, local_path, done: pr.done, total: pr.total, unavailable, waiting_for })
    }

    pub(super) fn od_cancel(&self, id: &str, item: &str) -> Result<(), OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        self.rt.block_on(h.od_cancel(&fid, &path)).map_err(od_err)
    }

    pub(super) fn od_pin(&self, id: &str, item: &str, on: bool) -> Result<SyncItem, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        self.rt.block_on(h.od_pin(&fid, &path, on)).map_err(od_err)?;
        self.item_now(&h, &fid, &path)
    }

    pub(super) fn od_evict(&self, id: &str, item: &str) -> Result<SyncEvicted, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        Ok(evicted_of(self.rt.block_on(h.od_evict(&fid, &path)).map_err(od_err)?))
    }

    pub(super) fn od_create(&self, id: &str, parent: &str, name: &str, dir: bool, contents: Option<&str>) -> Result<SyncItem, OdError> {
        check_name(name)?;
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = join(&self.item_path(&h, &fid, parent)?, name);
        if dir {
            self.rt.block_on(h.od_mkdir(&fid, &path)).map_err(od_err)?;
        } else {
            let from = contents.ok_or_else(|| failed("A new file needs its content."))?;
            // Something there now (another device's, arrived first): the new file becomes a conflict copy.
            let at = self.rt.block_on(h.od_write(&fid, &path, std::path::Path::new(from), None)).map_err(od_err)?;
            return self.item_now(&h, &fid, &at);
        }
        self.item_now(&h, &fid, &path)
    }

    pub(super) fn od_modify(&self, id: &str, item: &str, parent: Option<&str>, name: Option<&str>, contents: Option<&str>, base: Option<&str>) -> Result<SyncItem, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let mut path = self.item_path(&h, &fid, item)?;
        // The edit's base against the content as it is now, before any rename: a rename, or a new version with the same
        // content (a merge, an absorbed delete), is no conflict.
        let current = h.od_item_at(&fid, &path).map_err(od_err)?.map(|i| i.content_version);
        let base = match (base, &current) {
            (Some(b), Some(c)) if b == c => Some(c.clone()),
            (b, _) => b.map(str::to_string),
        };
        if parent.is_some() || name.is_some() {
            let (old_parent, old_name) = path.rsplit_once('/').map_or((String::new(), path.clone()), |(p, n)| (p.to_string(), n.to_string()));
            let new_parent = match parent {
                Some(p) => self.item_path(&h, &fid, p)?,
                None => old_parent,
            };
            let new_name = name.map_or(old_name, str::to_string);
            check_name(&new_name)?;
            let to = join(&new_parent, &new_name);
            if to != path {
                self.rt.block_on(h.od_rename(&fid, &path, &to)).map_err(od_err)?;
                path = to;
            }
        }
        if let Some(from) = contents {
            // Based on a version that moved on: the edit becomes a conflict copy (its item is returned).
            path = self.rt.block_on(h.od_write(&fid, &path, std::path::Path::new(from), base.as_deref())).map_err(od_err)?;
        }
        self.item_now(&h, &fid, &path)
    }

    pub(super) fn od_create_link(&self, id: &str, parent: &str, name: &str, target: &str) -> Result<SyncItem, OdError> {
        check_name(name)?;
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = join(&self.item_path(&h, &fid, parent)?, name);
        self.rt.block_on(h.od_link(&fid, &path, target)).map_err(od_err)?;
        self.item_now(&h, &fid, &path)
    }

    pub(super) fn od_in_place(&self, id: &str) -> Result<bool, OdError> {
        self.handle().map_err(not_running)?.od_in_place(&folder_id(id)?).map_err(od_err)
    }

    pub(super) fn od_set_in_place(&self, id: &str, on: bool) -> Result<(), OdError> {
        let h = self.handle().map_err(not_running)?;
        self.rt.block_on(h.od_set_in_place(&folder_id(id)?, on)).map_err(od_err)
    }

    pub(super) fn od_hydrated(&self, id: &str, item: &str, content_version: &str) -> Result<SyncItem, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        self.rt.block_on(h.od_hydrated(&fid, &path, content_version)).map_err(od_err)?;
        self.item_now(&h, &fid, &path)
    }

    pub(super) fn od_local_change(&self, id: &str, item: &str) -> Result<SyncLocalChange, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        Ok(match self.rt.block_on(h.od_local_change(&fid, &path)).map_err(od_err)? {
            seedwell_sync_net::LocalChange::Unchanged => SyncLocalChange::Unchanged,
            seedwell_sync_net::LocalChange::Modified { base } => SyncLocalChange::Modified { base },
            seedwell_sync_net::LocalChange::Stale => SyncLocalChange::Stale,
        })
    }

    pub(super) fn od_host_anchor(&self, id: &str) -> Result<Option<u64>, OdError> {
        self.handle().map_err(not_running)?.od_host_anchor(&folder_id(id)?).map_err(od_err)
    }

    pub(super) fn od_set_host_anchor(&self, id: &str, anchor: u64) -> Result<(), OdError> {
        self.handle().map_err(not_running)?.od_set_host_anchor(&folder_id(id)?, anchor).map_err(od_err)
    }

    pub(super) fn od_ignored(&self, id: &str, path: &str, dir: bool) -> Result<Option<SyncIgnored>, OdError> {
        let h = self.handle().map_err(not_running)?;
        Ok(h.od_ignored(&folder_id(id)?, path, dir).map_err(od_err)?.map(|w| SyncIgnored { reason: w.words(), deletable: w.deletable }))
    }

    pub(super) fn od_replace_hold(&self, id: &str) -> Option<seedwell_sync::ondemand::Hold> {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return None };
        h.od_replace_hold(&fid)
    }

    pub(super) fn od_delete(&self, id: &str, item: &str, seen: Option<seedwell_sync_net::DeleteSeen>) -> Result<SyncDeleted, OdError> {
        let h = self.handle().map_err(not_running)?;
        let fid = folder_id(id)?;
        let path = self.item_path(&h, &fid, item)?;
        if path.is_empty() {
            return Err(failed("The folder itself is removed with Stop Syncing.").into());
        }
        Ok(match self.rt.block_on(h.od_delete_seen(&fid, &path, seen)).map_err(od_err)? {
            seedwell_sync::ondemand::Deleted::Deleted { items, failed } => SyncDeleted { deleted: items, freed: None, failed: failed_of(failed) },
            seedwell_sync::ondemand::Deleted::Freed(e) => SyncDeleted { deleted: 0, failed: failed_of(e.failed.clone()), freed: Some(evicted_of(e)) },
        })
    }
}

// ------------------------------------------------------------------------------------------ the mock

/// A mock on-demand folder's items (by identifier), and its change counter.
#[derive(Default)]
pub(super) struct MockOd {
    items: BTreeMap<String, SyncItem>,
    seq: u64,
    /// The sequence each item last changed at, and deletes by identifier.
    changed: BTreeMap<String, u64>,
    deleted: Vec<(u64, String)>,
    /// Kept in place, and the host's anchor.
    in_place: bool,
    host_anchor: Option<u64>,
}

impl MockOd {
    /// A few folders and files in every state the Finder draws.
    fn sample() -> MockOd {
        let mut od = MockOd::default();
        let mut add = |path: &str, kind: SyncItemKind, size: u64, state: SyncItemState, pinned: bool| {
            let (parent, name) = path.rsplit_once('/').map_or(("", path), |(p, n)| (p, n));
            let parent_id = if parent.is_empty() { ROOT_ID.to_string() } else { format!("m:{parent}") };
            od.put(SyncItem {
                id: format!("m:{path}"),
                parent_id,
                path: path.into(),
                name: name.into(),
                kind,
                size,
                mtime_ns: 1_792_000_000_000_000_000,
                state,
                pinned,
                content_version: format!("{size:x}"),
                metadata_version: format!("{size:x}-1"),
                exec: false,
                symlink_target: None,
                conflict_of: None,
                in_place: false,
            });
        };
        use SyncItemKind::{Dir, File};
        use SyncItemState::{Downloaded, Downloading, ModifiedHere, OnlineOnly};
        add("Photos", Dir, 0, Downloaded, false);
        add("Photos/beach.jpg", File, 3_200_000, OnlineOnly, false);
        add("Photos/sunset.heic", File, 2_100_000, Downloading, false);
        add("Projects", Dir, 0, Downloaded, true);
        add("Projects/plan.md", File, 4_096, Downloaded, true);
        add("Projects/draft.pages", File, 512_000, ModifiedHere, true);
        add("notes.txt", File, 1_024, Downloaded, false);
        od
    }

    fn put(&mut self, i: SyncItem) {
        self.seq += 1;
        self.changed.insert(i.id.clone(), self.seq);
        self.items.insert(i.id.clone(), i);
    }

    fn get(&self, id: &str) -> Result<SyncItem, OdError> {
        self.items.get(id).cloned().ok_or_else(|| no_item(id))
    }

    fn children(&self, id: &str) -> Vec<SyncItem> {
        self.items.values().filter(|i| i.parent_id == id).cloned().collect()
    }

    fn under(&self, id: &str) -> Vec<String> {
        let mut out = vec![id.to_string()];
        let mut i = 0;
        while i < out.len() {
            let parent = out[i].clone();
            out.extend(self.items.values().filter(|c| c.parent_id == parent).map(|c| c.id.clone()));
            i += 1;
        }
        out
    }
}

impl MockSync {
    fn with_od<T>(&self, id: &str, f: impl FnOnce(&mut MockOd) -> Result<T, OdError>) -> Result<T, OdError> {
        let on = lock(&self.state).folders.iter().any(|m| m.f.id == id && m.f.on_demand);
        if !on {
            return Err(not_on_demand());
        }
        let mut od = lock(&self.od);
        f(od.entry(id.to_string()).or_insert_with(MockOd::sample))
    }

    /// The mock's *Files on demand*: a full folder only offers it (its files stay); an on-demand one goes full.
    pub(super) fn od_set_files_on_demand(&self, id: &str, on: bool) -> Result<SyncFolder, CoreError> {
        let here = lock(&self.state).folders.iter().any(|m| m.f.id == id && m.f.on_demand);
        if here {
            return if on { self.with(id, |m| m.f.clone()) } else { self.od_set_mode(id, false) };
        }
        self.with(id, |m| {
            m.f.on_demand_others = on;
            m.f.clone()
        })
    }

    pub(super) fn od_set_mode(&self, id: &str, on: bool) -> Result<SyncFolder, CoreError> {
        let f = self.with(id, |m| {
            m.f.on_demand = on;
            m.f.on_demand_others = false;
            m.f.clone()
        })?;
        if !on {
            lock(&self.od).remove(id);
        }
        Ok(f)
    }

    pub(super) fn od_item(&self, id: &str, item: &str) -> Result<Option<SyncItem>, OdError> {
        self.with_od(id, |od| Ok(od.items.get(item).cloned()))
    }

    pub(super) fn od_children(&self, id: &str, item: &str) -> Result<SyncItemPage, OdError> {
        self.with_od(id, |od| Ok(SyncItemPage { items: od.children(item), next: None }))
    }

    pub(super) fn od_changes(&self, id: &str, anchor: u64) -> Result<SyncChangePage, OdError> {
        self.with_od(id, |od| {
            let items = od.changed.iter().filter(|(_, s)| **s > anchor).filter_map(|(i, _)| od.items.get(i).cloned()).collect();
            let deleted = od.deleted.iter().filter(|(s, _)| *s > anchor).map(|(_, i)| i.clone()).collect();
            Ok(SyncChangePage { items, deleted, anchor: od.seq, more: false })
        })
    }

    /// The mock fetches at once.
    pub(super) fn od_fetch(&self, id: &str, item: &str) -> Result<SyncFetch, OdError> {
        self.with_od(id, |od| {
            let mut ids = od.under(item);
            ids.retain(|i| od.items.get(i).is_some_and(|x| x.kind == SyncItemKind::File && matches!(x.state, SyncItemState::OnlineOnly | SyncItemState::Downloading)));
            for i in ids {
                let mut x = od.get(&i)?;
                x.state = SyncItemState::Downloaded;
                od.put(x);
            }
            let now = od.get(item)?;
            Ok(SyncFetch { local_path: None, done: now.size, total: now.size, item: now, unavailable: Vec::new(), waiting_for: None })
        })
    }

    pub(super) fn od_pin(&self, id: &str, item: &str, on: bool) -> Result<SyncItem, OdError> {
        self.with_od(id, |od| {
            for i in od.under(item) {
                let mut x = od.get(&i)?;
                x.pinned = on;
                if on && x.state == SyncItemState::OnlineOnly && x.kind == SyncItemKind::File {
                    x.state = SyncItemState::Downloaded;
                }
                od.put(x);
            }
            od.get(item)
        })
    }

    pub(super) fn od_evict(&self, id: &str, item: &str) -> Result<SyncEvicted, OdError> {
        self.with_od(id, |od| {
            let mut e = SyncEvicted::default();
            for i in od.under(item) {
                let mut x = od.get(&i)?;
                if x.kind != SyncItemKind::File || x.state == SyncItemState::OnlineOnly {
                    continue;
                }
                if x.pinned || x.state == SyncItemState::ModifiedHere {
                    e.kept += 1;
                    continue;
                }
                x.state = SyncItemState::OnlineOnly;
                e.files += 1;
                e.bytes += x.size;
                od.put(x);
            }
            Ok(e)
        })
    }

    pub(super) fn od_ignored(&self, id: &str, path: &str, dir: bool) -> Result<Option<SyncIgnored>, OdError> {
        self.with_od(id, |_| Ok(mock_ignored(path, dir)))
    }

    pub(super) fn od_create(&self, id: &str, parent: &str, name: &str, dir: bool) -> Result<SyncItem, OdError> {
        check_name(name)?;
        self.with_od(id, |od| {
            let parent_path = if parent == ROOT_ID { String::new() } else { od.get(parent)?.path };
            let path = join(&parent_path, name);
            if let Some(i) = mock_ignored(&path, dir) {
                return Err(OdError { kind: OdKind::Ignored, error: failed(format!("“{name}” is not synced: {}", i.reason)) });
            }
            let i = SyncItem {
                id: format!("m:{path}"),
                parent_id: parent.to_string(),
                name: name.into(),
                kind: if dir { SyncItemKind::Dir } else { SyncItemKind::File },
                size: 0,
                mtime_ns: 1_792_000_000_000_000_000,
                state: if dir { SyncItemState::Downloaded } else { SyncItemState::ModifiedHere },
                pinned: false,
                content_version: "0".into(),
                metadata_version: "0-1".into(),
                exec: false,
                symlink_target: None,
                conflict_of: None,
                in_place: false,
                path,
            };
            od.put(i.clone());
            Ok(i)
        })
    }

    pub(super) fn od_rename(&self, id: &str, item: &str, parent: Option<&str>, name: Option<&str>) -> Result<SyncItem, OdError> {
        if let Some(n) = name {
            check_name(n)?;
        }
        self.with_od(id, |od| {
            let mut x = od.get(item)?;
            if let Some(p) = parent {
                x.parent_id = p.to_string();
            }
            if let Some(n) = name {
                x.name = n.to_string();
            }
            let parent_path = if x.parent_id == ROOT_ID { String::new() } else { od.get(&x.parent_id)?.path };
            x.path = join(&parent_path, &x.name);
            if let Some(i) = mock_ignored(&x.path, x.kind == SyncItemKind::Dir) {
                // Onto a name not synced: the item leaves the folder.
                for gone in od.under(item) {
                    od.items.remove(&gone);
                    od.changed.remove(&gone);
                    od.seq += 1;
                    od.deleted.push((od.seq, gone));
                }
                return Err(OdError { kind: OdKind::Ignored, error: failed(format!("“{}” is not synced: {}", x.name, i.reason)) });
            }
            od.put(x.clone());
            Ok(x)
        })
    }

    pub(super) fn od_in_place(&self, id: &str) -> Result<bool, OdError> {
        self.with_od(id, |od| Ok(od.in_place))
    }

    pub(super) fn od_set_in_place(&self, id: &str, on: bool) -> Result<(), OdError> {
        self.with_od(id, |od| {
            od.in_place = on;
            Ok(())
        })
    }

    /// The mock's placeholders hold what they are given.
    pub(super) fn od_hydrated(&self, id: &str, item: &str, content_version: &str) -> Result<SyncItem, OdError> {
        self.with_od(id, |od| {
            let mut x = od.get(item)?;
            if !od.in_place {
                return Err(OdError { kind: OdKind::Other, error: failed("This folder keeps its content in Seedwell's storage, not in place.") });
            }
            if x.content_version != content_version {
                return Err(OdError { kind: OdKind::Changed, error: failed(format!("{}: a newer version arrived meanwhile", x.path)) });
            }
            x.in_place = true;
            od.put(x.clone());
            Ok(x)
        })
    }

    pub(super) fn od_local_change(&self, id: &str, item: &str) -> Result<SyncLocalChange, OdError> {
        self.with_od(id, |od| {
            od.get(item)?;
            Ok(SyncLocalChange::Unchanged)
        })
    }

    pub(super) fn od_host_anchor(&self, id: &str) -> Result<Option<u64>, OdError> {
        self.with_od(id, |od| Ok(od.host_anchor))
    }

    pub(super) fn od_set_host_anchor(&self, id: &str, anchor: u64) -> Result<(), OdError> {
        self.with_od(id, |od| {
            od.host_anchor = Some(anchor);
            Ok(())
        })
    }

    pub(super) fn od_delete(&self, id: &str, item: &str) -> Result<SyncDeleted, OdError> {
        self.with_od(id, |od| {
            let ids = od.under(item);
            for i in &ids {
                od.items.remove(i);
                od.changed.remove(i);
                od.seq += 1;
                od.deleted.push((od.seq, i.clone()));
            }
            Ok(SyncDeleted { deleted: ids.len() as u64, ..SyncDeleted::default() })
        })
    }
}

/// The mock's ignores: the built-in list.
fn mock_ignored(path: &str, dir: bool) -> Option<SyncIgnored> {
    seedwell_sync::ignore::Ignore::defaults().why(path, dir).map(|w| SyncIgnored { reason: w.words(), deletable: w.deletable })
}

// ------------------------------------------------------------------------------------------ the app's calls

/// On-demand folders (SPEC §7G.11): what the File Provider extension (through the app) and Settings call. Items are
/// named by their identifier (`root` is the folder). Calls that change something block (a fetch waits up to
/// `wait_ms`): call them off the main thread.
impl Core {
    /// Frees this computer's local copies of a folder (`on_demand`: its files move into this computer's cache, all of
    /// them still downloaded; refused while a torrent uses files in it), or makes an on-demand folder full again (the
    /// files it holds move back to `path`, or the folder's place, which must be free; the rest is fetched). The user's
    /// explicit choice only: the dialogs' *Files on demand* is [`Core::sync_set_files_on_demand`], which never moves a
    /// folder's files.
    pub fn sync_set_on_demand(&self, id: String, on_demand: bool, path: Option<String>) -> Result<SyncFolder, CoreError> {
        self.backend.sync().set_on_demand(&id, on_demand, path.as_deref())
    }

    /// *Files on demand* as the Add and Edit dialogs switch it (SPEC 7G.11, *Modes*): on a folder whose files are on
    /// this computer it reads, moves and changes nothing (the folder stays full at its path, torrents seeding from it
    /// keep seeding) and the devices that do not hold its files get placeholders; off on a folder that is on demand
    /// here makes it full again at `path` or its place.
    pub fn sync_set_files_on_demand(&self, id: String, on_demand: bool, path: Option<String>) -> Result<SyncFolder, CoreError> {
        self.backend.sync().set_files_on_demand(&id, on_demand, path.as_deref())
    }

    /// Adds a folder of this computer with its local copies freed: its files move into this computer's storage before
    /// it ever opens (all still here), so it is added whole or not at all, and can be tried again (a move cut off is
    /// finished at the next start; one that cannot be finished now keeps the folder, held back, and says so). The
    /// explicit choice only (the Add dialog adds a full folder that offers on demand).
    pub fn sync_add_folder_on_demand(&self, path: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().add_folder_on_demand(&path)
    }

    /// Joins a folder on demand: nothing is downloaded until asked for; `place` is where the host shows it.
    pub fn sync_join_on_demand(&self, link: String, place: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().join_on_demand(&link, &place)
    }
}

impl Core {
    /// Refuses a folder that is not on demand (`SyncErrorKind::NotOnDemand`, as before the Mac's hub showed full folders
    /// too): these calls are an on-demand folder's host's (Windows' Cloud Files), which must never take a full folder's
    /// files for placeholders. The hub reaches full folders through its own server ([`crate::sync_host`]).
    fn on_demand_only(&self, id: &str) -> Result<(), CoreError> {
        if self.backend.sync().configured(id) == Some(Some(false)) {
            return Err(not_on_demand().into());
        }
        Ok(())
    }
}

#[uniffi::export]
impl Core {
    /// The Add modal's note for a folder of this computer added with Files on demand: its files stay where they are
    /// (`path` is not read: nothing is moved or copied, wherever it is).
    pub fn sync_on_demand_add_note(&self, path: String) -> String {
        let _ = path;
        crate::sync_text::sync_on_demand_note(crate::sync_text::SyncOnDemandChange::Add, String::new())
    }

    /// One item, or `None` when the identifier names nothing (any more).
    pub fn sync_item(&self, id: String, item: String) -> Result<Option<SyncItem>, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_item(&id, &item).map_err(CoreError::from)
    }

    /// A page of a folder item's children.
    pub fn sync_children(&self, id: String, item: String, cursor: Option<String>, limit: u32) -> Result<SyncItemPage, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_children(&id, &item, cursor.as_deref(), limit).map_err(CoreError::from)
    }

    /// What changed since `anchor` (0: everything).
    pub fn sync_changes(&self, id: String, anchor: u64, limit: u32) -> Result<SyncChangePage, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_changes(&id, anchor, limit).map_err(CoreError::from)
    }

    /// Fetches an item's content (a folder: every file below it) and waits up to `wait_ms` for it (0: only asks).
    /// Not here yet when that ends: the answer says how far it got, and the host calls again to wait on. The core
    /// gives up itself, failing with `SyncErrorKind::NotHereYet` (and taking the request back), as soon as no
    /// connected device has the content and none is coming up, or none of it came for a while (SPEC §7G.11).
    pub fn sync_fetch(&self, id: String, item: String, wait_ms: u64) -> Result<SyncFetch, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_fetch(&id, &item, wait_ms).map_err(CoreError::from)
    }

    /// Takes a fetch back (what is pinned stays wanted).
    pub fn sync_cancel_fetch(&self, id: String, item: String) -> Result<(), CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_cancel(&id, &item).map_err(CoreError::from)
    }

    /// Keeps an item on this computer ("Always Keep on This Device"), or no longer.
    pub fn sync_pin(&self, id: String, item: String, pinned: bool) -> Result<SyncItem, CoreError> {
        self.backend.sync().od_pin(&id, &item, pinned).map_err(CoreError::from)
    }

    /// Frees an item's space ("Remove Download"): it stays, online only. Pinned files and the only copy are kept.
    pub fn sync_evict(&self, id: String, item: String) -> Result<SyncEvicted, CoreError> {
        self.backend.sync().od_evict(&id, &item).map_err(CoreError::from)
    }

    /// The user made a file (its content at `contents`, copied) or folder in `parent`. A name the folder does not sync
    /// (Office's `~$…` owner files, `~….tmp`, `Thumbs.db`, `desktop.ini`, the folder's `.seedwellignore`) fails with
    /// `SyncErrorKind::Ignored`: nothing is taken, and the host leaves it as an ordinary file. At the name of an item the
    /// host deleted a moment ago (within `REPLACE_WINDOW`, 5 s: a save by replace) the new file is that item, changed:
    /// its identifier is returned, and other devices see an edit (SPEC §7G.11).
    ///
    /// A folder kept in place (Windows) that another device deleted and the host kept, because it holds names the folder
    /// does not sync and may not delete (`~keep.tmp`), fails with `Ignored` as well whenever it is offered again (the
    /// host's sweep at each start): it holds no synced file at any depth, so it stays the host's plain folder, nothing is
    /// recorded or sent, and the folder shows the full folder's issue ("kept: …") once (*Kept folders*). Once a synced
    /// file is in it, the same call takes it up (then the file, adopted as usual). A file the host adopts a second time
    /// (its own placeholder, filled and unchanged since) returns its item as it is, never a conflict copy.
    /// While the host's file is busy (another program holds it, or it changed during every copy) it fails with
    /// `SyncErrorKind::Busy`, the one error the host tries again; any other fails for good.
    pub fn sync_create_item(&self, id: String, parent: String, name: String, is_dir: bool, contents: Option<String>) -> Result<SyncItem, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_create(&id, &parent, &name, is_dir, contents.as_deref()).map_err(CoreError::from)
    }

    /// The user moved (`parent`), renamed (`name`) or changed (`contents`, copied) an item. Onto a name the folder does
    /// not sync it fails with `SyncErrorKind::Ignored` once the item left the folder (deleted everywhere, its content
    /// the host's ordinary file now), or `IgnoredNotHere` when its content is not here (nothing changed). `base_version` is the
    /// item's `content_version` the change of content started from (checked before a rename in the same call): when the item moved on
    /// since (another device's version came first), the content becomes a conflict copy, named as a full folder names
    /// one, whose item is returned; the other version stays. A new file (`sync_create_item`) where something is now
    /// becomes a conflict copy the same way. One content makes one copy: the same content reported again returns the
    /// copy made already (nothing written), and the item's current content returns the item (no conflict, no new
    /// version), however often a host reports it.
    /// While the host's file is busy (another program holds it, or it changed during every copy) it fails with
    /// `SyncErrorKind::Busy`, the one error the host tries again; any other fails for good.
    pub fn sync_modify_item(
        &self,
        id: String,
        item: String,
        parent: Option<String>,
        name: Option<String>,
        contents: Option<String>,
        base_version: Option<String>,
    ) -> Result<SyncItem, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_modify(&id, &item, parent.as_deref(), name.as_deref(), contents.as_deref(), base_version.as_deref()).map_err(CoreError::from)
    }

    /// The user deleted an item (and everything below it), on every device; on a read-only member the delete frees the
    /// content instead (`freed`: the host puts the item back, online only). Other devices and the host's change feed
    /// hear of it after `REPLACE_WINDOW` (5 s), so a new file at its name meanwhile reaches them as one edit.
    pub fn sync_delete_item(&self, id: String, item: String) -> Result<SyncDeleted, CoreError> {
        self.backend.sync().od_delete(&id, &item, None).map_err(CoreError::from)
    }

    /// Whether on-demand folder `id` keeps its content in place: in the host's placeholders at the folder's place
    /// (Windows' Cloud Files hydrates into them), each file stored once (SPEC §7G.11).
    pub fn sync_in_place(&self, id: String) -> Result<bool, CoreError> {
        self.backend.sync().od_in_place(&id).map_err(CoreError::from)
    }

    /// Keeps on-demand folder `id`'s content in place (`true`: the Windows host, for each folder it registers as a sync
    /// root, before it fills any placeholder) or in the core's cache. Saved with the folder; the folder starts again to
    /// take it. Off, the content in placeholders comes back into the cache first (the host lets go of them before).
    pub fn sync_set_in_place(&self, id: String, in_place: bool) -> Result<(), CoreError> {
        self.backend.sync().od_set_in_place(&id, in_place).map_err(CoreError::from)
    }

    /// The host filled `item`'s placeholder with the content `content_version` that `sync_fetch` handed it (Cloud
    /// Files: after the last transfer of a fetch). The core checks the placeholder holds exactly that content, then
    /// drops its own copy: the item comes back `in_place`. Refused (`OnDemand { Changed }`) when a newer version arrived
    /// meanwhile or the placeholder holds something else (the user writing to it already): ask `sync_local_change`.
    ///
    /// The promise: the check never stands in the way of the user's program. It runs the moment the read that filled
    /// the file returns, which is when a program that read the file saves it; one that opens it sharing no reading
    /// (PowerShell's `Set-Content`, .NET's `FileShare.None`) would be refused by any reader on Windows ("being used by
    /// another process"). The core reads the placeholder giving way (`seedwell_platform::fs::open_yielding`): that open
    /// goes on, and the call fails `Changed` (nothing checked), so the program's close is what the host reports.
    pub fn sync_hydrated(&self, id: String, item: String, content_version: String) -> Result<SyncItem, CoreError> {
        self.backend.sync().od_hydrated(&id, &item, &content_version).map_err(CoreError::from)
    }

    /// What `item`'s placeholder holds against the core's record, in a folder kept in place: the host asks when a
    /// filled placeholder was written and closed, and before it dehydrates or overwrites one the core did not just
    /// free (see [`SyncLocalChange`]). Reads the placeholder when its size, time or file id moved: call it off the UI
    /// thread.
    /// While the host's file is busy (another program holds it, or it changed during every copy) it fails with
    /// `SyncErrorKind::Busy`, the one error the host tries again; any other fails for good. Its read gives way to a
    /// program that opens the file meanwhile (as `sync_hydrated`'s does), and the call then fails `Busy` too.
    pub fn sync_local_change(&self, id: String, item: String) -> Result<SyncLocalChange, CoreError> {
        self.backend.sync().od_local_change(&id, &item).map_err(CoreError::from)
    }

    /// Why `path` (a folder with `is_dir`; `/` between names) is a name on-demand folder `id` does not sync, if it is (the
    /// rules a full folder applies, SPEC §7G.2). For a host deciding about an ordinary file of its own, such as one left
    /// in a folder the feed deletes (`deletable`). Never waits for the folder's core.
    pub fn sync_ignored(&self, id: String, path: String, is_dir: bool) -> Result<Option<SyncIgnored>, CoreError> {
        self.on_demand_only(&id)?;
        self.backend.sync().od_ignored(&id, &path, is_dir).map_err(CoreError::from)
    }

    /// The host's last change-feed anchor of on-demand folder `id`, kept with the folder (`None`: none yet, or the
    /// folder was switched since: list it whole with `sync_children`, from `sync_changes(id, 0, …)`'s anchor).
    pub fn sync_host_anchor(&self, id: String) -> Result<Option<u64>, CoreError> {
        self.backend.sync().od_host_anchor(&id).map_err(CoreError::from)
    }

    /// The host applied every change of folder `id` up to `anchor` (a page of `sync_changes`, or a whole listing):
    /// kept with the folder, and deleted with it.
    pub fn sync_set_host_anchor(&self, id: String, anchor: u64) -> Result<(), CoreError> {
        self.backend.sync().od_set_host_anchor(&id, anchor).map_err(CoreError::from)
    }
}

/// The on-demand calls of [`super::SyncBackend`] for the mock (`--mock`).
pub(super) fn mock_join(m: &MockSync, link: &str, place: &str) -> Result<SyncFolder, CoreError> {
    let mut f = super::SyncBackend::join(m, link, place)?;
    f = m.od_set_mode(&f.id, true)?;
    Ok(f)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    fn core(mock: bool, dir: &std::path::Path) -> Arc<Core> {
        if !mock {
            let store = crate::SettingsStore::new(dir);
            let mut st = store.load_settings();
            st.folders.download_dir = dir.join("done").display().to_string();
            st.folders.incomplete_dir = dir.join("incomplete").display().to_string();
            st.folders.watch.clear();
            st.folders.torrent_after_add = crate::TorrentFileAction::Leave;
            st.network.port_mapping = false;
            st.network.dht = false;
            store.save_settings_since(&store.load_settings(), &st).unwrap();
        }
        let c = Core::new(crate::CoreOptions { config_dir: dir.display().to_string(), mock, allow_loopback_trackers: false, forbidden_root: None }).unwrap();
        let t0 = Instant::now();
        while !c.sync_snapshot().running {
            assert!(t0.elapsed().as_secs() < 20, "sync did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        c
    }

    /// Windows' Cloud Files host calls these directly for the folders it hosts: fails if any of them serves a full
    /// folder (the core serves full folders to the Mac's hub through its own server only). A fetch would hand the host a
    /// full folder's own file for a placeholder's content, and a create or modify would write in it as if it were one.
    #[test]
    fn the_hosts_calls_refuse_a_full_folder() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let docs = work.path().join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.txt"), b"hello").unwrap();
        let f = c.sync_add_folder(docs.display().to_string()).unwrap();
        assert!(!f.on_demand);
        let t0 = Instant::now();
        while c.sync_snapshot().folders.iter().find(|x| x.id == f.id).is_none_or(|x| x.files == 0) {
            assert!(t0.elapsed().as_secs() < 20, "scanned");
            std::thread::sleep(Duration::from_millis(50));
        }
        let up = work.path().join("up");
        std::fs::write(&up, b"x").unwrap();
        let up = up.display().to_string();
        let id = || f.id.clone();
        let refused = |r: Result<(), CoreError>, what: &str| {
            assert!(matches!(&r, Err(CoreError::OnDemand { kind: SyncErrorKind::NotOnDemand, .. })), "{what}: {r:?}");
        };
        refused(c.sync_item(id(), ROOT_ID.into()).map(|_| ()), "item");
        refused(c.sync_children(id(), ROOT_ID.into(), None, 10).map(|_| ()), "children");
        refused(c.sync_changes(id(), 0, 10).map(|_| ()), "changes");
        refused(c.sync_fetch(id(), ROOT_ID.into(), 0).map(|_| ()), "fetch");
        refused(c.sync_cancel_fetch(id(), ROOT_ID.into()), "cancel");
        refused(c.sync_create_item(id(), ROOT_ID.into(), "new.txt".into(), false, Some(up.clone())).map(|_| ()), "create");
        refused(c.sync_modify_item(id(), ROOT_ID.into(), None, Some("x".into()), None, None).map(|_| ()), "modify");
        refused(c.sync_ignored(id(), "a.txt".into(), false).map(|_| ()), "ignored");
        refused(c.sync_pin(id(), ROOT_ID.into(), true).map(|_| ()), "pin");
        refused(c.sync_evict(id(), ROOT_ID.into()).map(|_| ()), "evict");
        assert!(!docs.join("new.txt").exists(), "nothing written");
    }

    #[test]
    fn the_mock_has_an_on_demand_folder_in_every_state() {
        let d = tempfile::tempdir().unwrap();
        let c = core(true, d.path());
        let f = c.sync_snapshot().folders[0].clone();
        assert!(c.sync_children(f.id.clone(), ROOT_ID.into(), None, 100).is_err(), "not on demand yet");
        assert!(c.sync_set_on_demand(f.id.clone(), true, None).unwrap().on_demand);
        let root = c.sync_children(f.id.clone(), ROOT_ID.into(), None, 100).unwrap().items;
        assert_eq!(root.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["Photos", "Projects", "notes.txt"]);
        let photos = c.sync_children(f.id.clone(), "m:Photos".into(), None, 100).unwrap().items;
        assert_eq!(photos[0].state, SyncItemState::OnlineOnly);
        let got = c.sync_fetch(f.id.clone(), photos[0].id.clone(), 1000).unwrap();
        assert_eq!(got.item.state, SyncItemState::Downloaded);
        let e = c.sync_evict(f.id.clone(), "m:Projects".into()).unwrap();
        assert_eq!((e.files, e.kept), (0, 2), "pinned, and only here");
        let anchor = c.sync_changes(f.id.clone(), 0, 100).unwrap().anchor;
        let made = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "New".into(), true, None).unwrap();
        let moved = c.sync_modify_item(f.id.clone(), "m:notes.txt".into(), Some(made.id.clone()), Some("n.txt".into()), None, None).unwrap();
        assert_eq!(moved.path, "New/n.txt");
        assert_eq!(c.sync_delete_item(f.id.clone(), "m:Photos".into()).unwrap().deleted, 3);
        let ch = c.sync_changes(f.id.clone(), anchor, 100).unwrap();
        assert_eq!((ch.items.len(), ch.deleted.len()), (2, 3));
    }

    #[test]
    fn the_real_core_runs_an_on_demand_folder_by_item() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let docs = work.path().join("Docs");
        std::fs::create_dir_all(docs.join("sub")).unwrap();
        std::fs::write(docs.join("sub/a.txt"), b"hello").unwrap();
        let f = c.sync_add_folder(docs.display().to_string()).unwrap();
        assert!(!f.on_demand);
        let f = c.sync_set_on_demand(f.id.clone(), true, None).unwrap();
        assert!(f.on_demand && !docs.exists());
        // The switch reopens the folder, which scans its files again in steps (SPEC §7G.2): its items appear as each
        // step commits, so wait for them (a slow machine takes longer than the switch itself).
        let listed = |parent: &str, name: Option<&str>| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let items = c.sync_children(f.id.clone(), parent.into(), None, 100).unwrap().items;
                if let Some(i) = items.iter().find(|i| name.is_none_or(|n| i.name == n)) {
                    return i.clone();
                }
                assert!(std::time::Instant::now() < end, "{name:?} is not listed under {parent} after 20 s");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let sub = listed(ROOT_ID, Some("sub"));
        assert_eq!(sub.kind, SyncItemKind::Dir);
        let a = listed(&sub.id, None);
        assert_eq!((a.size, a.state), (5, SyncItemState::ModifiedHere));
        let got = c.sync_fetch(f.id.clone(), a.id.clone(), 1000).unwrap();
        assert_eq!(std::fs::read(got.local_path.unwrap()).unwrap(), b"hello");

        // The host's changes, by identifier.
        let src = work.path().join("from-host.txt");
        std::fs::write(&src, b"from the host").unwrap();
        let b = c.sync_create_item(f.id.clone(), sub.id.clone(), "b.txt".into(), false, Some(src.display().to_string())).unwrap();
        assert_eq!((b.path.as_str(), b.size), ("sub/b.txt", 13));
        let n = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "New".into(), true, None).unwrap();
        let moved = c.sync_modify_item(f.id.clone(), a.id.clone(), Some(n.id.clone()), Some("aa.txt".into()), None, None).unwrap();
        assert_eq!((moved.id.as_str(), moved.path.as_str(), moved.parent_id.as_str()), (a.id.as_str(), "New/aa.txt", n.id.as_str()));
        std::fs::write(&src, b"changed by the host").unwrap();
        let changed = c.sync_modify_item(f.id.clone(), b.id.clone(), None, None, Some(src.display().to_string()), Some(b.content_version.clone())).unwrap();
        assert_ne!(changed.content_version, b.content_version);
        // Renamed and changed in one call, from the content it had: no conflict (a rename changes no content).
        std::fs::write(&src, b"changed and renamed").unwrap();
        let both = c
            .sync_modify_item(f.id.clone(), b.id.clone(), None, Some("bb.txt".into()), Some(src.display().to_string()), Some(changed.content_version.clone()))
            .unwrap();
        assert_eq!(both.path, "sub/bb.txt");
        // From content that moved on since: a conflict copy, the other version stays.
        std::fs::write(&src, b"from an old version").unwrap();
        let copy = c.sync_modify_item(f.id.clone(), b.id.clone(), None, None, Some(src.display().to_string()), Some(b.content_version.clone())).unwrap();
        assert!(copy.path.contains("conflict") || copy.conflict_of.is_some(), "{copy:?}");
        assert_eq!(c.sync_delete_item(f.id.clone(), sub.id.clone()).unwrap().deleted, 3, "the folder, bb.txt and the conflict copy");
        assert!(c.sync_item(f.id.clone(), sub.id.clone()).unwrap().is_none());
        assert!(c.sync_delete_item(f.id.clone(), ROOT_ID.into()).is_err(), "the folder itself is not deleted this way");
        assert!(c.sync_create_item(f.id.clone(), ROOT_ID.into(), "a/b".into(), true, None).is_err());
        let p = c.sync_pin(f.id.clone(), n.id.clone(), true).unwrap();
        assert!(p.pinned);
    }

    /// The bug (0.1.18): *Files on demand* in the Add and Edit dialogs moved the folder's files into Seedwell's
    /// storage, from under the torrents seeding from it. On a folder whose files are here it now moves, renames and
    /// changes nothing: every file stays at its path with the same file id, the folder stays full there, and only the
    /// devices without the files get placeholders.
    #[cfg(unix)]
    #[test]
    fn files_on_demand_from_the_dialogs_leaves_a_folders_files_where_they_are() {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let state = work.path().join("state");
        let c = core(false, &state);
        let movies = work.path().join("Movies");
        std::fs::create_dir_all(movies.join("V for Vendetta (2005)")).unwrap();
        let film = movies.join("V for Vendetta (2005)/V.for.Vendetta.mkv");
        std::fs::write(&film, b"a film").unwrap();
        let stamp = |p: &std::path::Path| std::fs::metadata(p).map(|m| (m.ino(), m.mtime_nsec(), m.len())).unwrap();
        // (A synced folder gets its `.seedwell` state folder inside, so the folder's own time changes: its file id does not.)
        let before = (stamp(&movies).0, stamp(&film));
        let form = crate::SyncAddForm { mode: crate::SyncAddMode::Local, folder: movies.display().to_string(), on_demand: true, ..c.sync_add_form(None) };
        let f = c.sync_add_start(form).unwrap();
        assert!(!f.on_demand && f.on_demand_others, "full here, on demand for the others: {f:?}");
        assert_eq!(f.path, movies.display().to_string(), "at the user's path, not the Seedwell folder");
        assert_eq!((stamp(&movies).0, stamp(&film)), before, "the same folder and file, untouched");
        assert!(!state.join("sync").join(format!("{}.cache", f.id)).exists(), "nothing went into Seedwell's storage");
        assert_eq!(c.sync_host_folder_state(f.id.clone()), crate::SyncHostFolderState::Full, "no file manager domain: the files are here");
        let e = c.sync_edit_form(f.id.clone());
        assert!(e.on_demand && !e.folder.as_ref().unwrap().on_demand, "the Edit dialog shows the switch on");
        // Off in Edit only takes the setting back; on again changes nothing either.
        let off = c.sync_edit_save(crate::SyncEditForm { on_demand: false, ..e }).unwrap();
        assert!(!off.on_demand && !off.on_demand_others);
        let on = c.sync_edit_save(crate::SyncEditForm { on_demand: true, ..c.sync_edit_form(f.id.clone()) }).unwrap();
        assert!(!on.on_demand && on.on_demand_others);
        assert_eq!((stamp(&movies).0, stamp(&film)), before);
        assert_eq!(std::fs::read(&film).unwrap(), b"a film");
    }

    #[test]
    fn the_mock_keeps_a_folder_in_place_and_says_why_a_call_failed() {
        let d = tempfile::tempdir().unwrap();
        let c = core(true, d.path());
        let f = c.sync_snapshot().folders[0].clone();
        // Typed for the host: not on demand yet.
        let e = c.sync_children(f.id.clone(), ROOT_ID.into(), None, 10).unwrap_err();
        assert!(matches!(&e, CoreError::OnDemand { kind: SyncErrorKind::NotOnDemand, message } if message == NOT_ON_DEMAND), "{e:?}");
        assert_eq!(crate::core_error_message(e), NOT_ON_DEMAND, "the same words");
        c.sync_set_on_demand(f.id.clone(), true, None).unwrap();
        assert!(!c.sync_in_place(f.id.clone()).unwrap());
        c.sync_set_in_place(f.id.clone(), true).unwrap();
        assert!(c.sync_in_place(f.id.clone()).unwrap());
        let notes = c.sync_item(f.id.clone(), "m:notes.txt".into()).unwrap().unwrap();
        assert!(!notes.in_place);
        let filled = c.sync_hydrated(f.id.clone(), notes.id.clone(), notes.content_version.clone()).unwrap();
        assert!(filled.in_place);
        let e = c.sync_hydrated(f.id.clone(), notes.id.clone(), "old".into()).unwrap_err();
        assert!(matches!(e, CoreError::OnDemand { kind: SyncErrorKind::Changed, .. }), "{e:?}");
        assert_eq!(c.sync_local_change(f.id.clone(), notes.id.clone()).unwrap(), SyncLocalChange::Unchanged);
        assert_eq!(c.sync_host_anchor(f.id.clone()).unwrap(), None);
        c.sync_set_host_anchor(f.id.clone(), u64::MAX).unwrap();
        assert_eq!(c.sync_host_anchor(f.id.clone()).unwrap(), Some(u64::MAX));
    }

    #[test]
    fn every_state_has_words_for_the_file_manager() {
        use SyncItemState::*;
        let all = [(OnlineOnly, false), (Downloading, false), (Downloaded, false), (Downloaded, true), (ModifiedHere, false), (Unavailable, false)];
        let texts: Vec<SyncStateText> = all.iter().map(|(s, p)| sync_item_state_text(*s, *p)).collect();
        for t in &texts {
            assert!(!t.label.is_empty() && t.tooltip.ends_with('.'), "{t:?}");
        }
        let labels: std::collections::HashSet<&str> = texts.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels.len(), all.len(), "each state reads apart");
        assert_eq!(sync_item_state_text(Unavailable, false).label, "Unavailable");
        assert_eq!(sync_item_state_text(ModifiedHere, true).label, "Only here", "a change no other device has, pinned or not");
    }

    #[test]
    fn only_what_the_user_can_act_on_is_told_and_once_a_while() {
        use crate::notify::{OD_QUIET_MS, ondemand_notice};
        let mut told = std::collections::HashMap::new();
        let n = ondemand_notice(&mut told, 0, "F", Some("Photos"), SyncErrorKind::Unavailable, "2026/beach.jpg").unwrap();
        assert_eq!(n.title, "Can't open “beach.jpg”");
        assert!(n.body.contains("“Photos”"), "{}", n.body);
        assert!(n.key.as_ref().is_some_and(|k| k.len() <= 64));
        assert_eq!(crate::notice_route(n.click.clone()), crate::NoticeRoute::Place { place: crate::LibraryPlace::FolderSync });
        assert!(ondemand_notice(&mut told, 1000, "F", Some("Photos"), SyncErrorKind::Unavailable, "2026/beach.jpg").is_none(), "told already");
        assert!(ondemand_notice(&mut told, 1000, "F", Some("Photos"), SyncErrorKind::NotHereYet, "2026/beach.jpg").is_some(), "another problem");
        assert!(ondemand_notice(&mut told, OD_QUIET_MS + 1, "F", Some("Photos"), SyncErrorKind::Unavailable, "2026/beach.jpg").is_some(), "again later");
        // A rename the file manager refused because the new name is not synced and the file not here: it cannot say why.
        let n = ondemand_notice(&mut told, 0, "F", Some("Photos"), SyncErrorKind::IgnoredNotHere, "2026/beach.jpg").unwrap();
        assert_eq!(n.title, "“beach.jpg” wasn't renamed");
        assert!(n.body.contains("Download it first") && n.body.contains("“Photos”"), "{}", n.body);
        for quiet in [
            SyncErrorKind::NoItem,
            SyncErrorKind::NotOnDemand,
            SyncErrorKind::Gone,
            SyncErrorKind::NotRunning,
            SyncErrorKind::AnchorExpired,
            SyncErrorKind::Changed,
            SyncErrorKind::Ignored,
        ] {
            assert!(ondemand_notice(&mut told, 0, "F", Some("Photos"), quiet, "x").is_none(), "{quiet:?}");
        }
        assert!(ondemand_notice(&mut told, 0, "G", None, SyncErrorKind::Unavailable, "x").is_none(), "a folder no longer here");
    }

    /// What Windows' host does when Word saves, call by call and with its timing, through the app's calls: Word's owner
    /// file and temp file appear (the watcher's `sync_create_item`: ignored, left ordinary files), the document is renamed
    /// aside to a temp name (NOTIFY_RENAME: `sync_modify_item` answers ignored, the item left the folder), and half a
    /// second later the watcher finds the new document closed at the old name (`sync_create_item`: the same item,
    /// changed). `sync_ignored` names the rule and whether it is deletable. The mock answers the same way.
    #[test]
    fn a_save_by_replace_through_the_app_keeps_the_item_and_leaves_temp_files_alone() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let docs = work.path().join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("Report.docx"), b"version one").unwrap();
        let f = c.sync_add_folder(docs.display().to_string()).unwrap();
        let f = c.sync_set_on_demand(f.id.clone(), true, None).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        let doc = loop {
            if let Some(i) = c.sync_children(f.id.clone(), ROOT_ID.into(), None, 100).unwrap().items.into_iter().next() {
                break i;
            }
            assert!(Instant::now() < end, "the document is not listed");
            std::thread::sleep(Duration::from_millis(20));
        };
        let kind = |e: CoreError| match e {
            CoreError::OnDemand { kind, message } => (kind, message),
            other => panic!("not typed: {other:?}"),
        };
        let src = work.path().join("written.docx");
        std::fs::write(&src, b"owner").unwrap();
        for name in ["~$Report.docx", "~WRD0000.tmp", "desktop.ini"] {
            let (k, why) = kind(c.sync_create_item(f.id.clone(), ROOT_ID.into(), name.into(), false, Some(src.display().to_string())).unwrap_err());
            assert_eq!(k, SyncErrorKind::Ignored, "{name}");
            assert!(why.contains(name) && why.contains("built-in"), "{why}");
        }
        let lock = c.sync_ignored(f.id.clone(), "~$Report.docx".into(), false).unwrap().unwrap();
        assert!(!lock.deletable && lock.reason.contains("~$*"), "{lock:?}");
        assert!(c.sync_ignored(f.id.clone(), "Thumbs.db".into(), false).unwrap().unwrap().deletable);
        assert_eq!(c.sync_ignored(f.id.clone(), "Report.docx".into(), false).unwrap(), None);
        let (k, _) = kind(c.sync_modify_item(f.id.clone(), doc.id.clone(), None, Some("~WRL0001.tmp".into()), None, None).unwrap_err());
        assert_eq!(k, SyncErrorKind::Ignored);
        assert!(c.sync_item(f.id.clone(), doc.id.clone()).unwrap().is_none(), "the item left the folder");
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(&src, b"version two").unwrap();
        let saved = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "Report.docx".into(), false, Some(src.display().to_string())).unwrap();
        assert_eq!((saved.id.as_str(), saved.size), (doc.id.as_str(), 11), "the same item, changed");
        assert_ne!(saved.content_version, doc.content_version);
        let names: Vec<String> = c.sync_children(f.id.clone(), ROOT_ID.into(), None, 100).unwrap().items.into_iter().map(|i| i.name).collect();
        assert_eq!(names, ["Report.docx"], "no temp file taken");

        let m = tempfile::tempdir().unwrap();
        let mock = core(true, m.path());
        let mf = mock.sync_snapshot().folders[0].clone();
        mock.sync_set_on_demand(mf.id.clone(), true, None).unwrap();
        let (k, _) = kind(mock.sync_create_item(mf.id.clone(), ROOT_ID.into(), "~$notes.txt".into(), false, None).unwrap_err());
        assert_eq!(k, SyncErrorKind::Ignored);
        let (k, _) = kind(mock.sync_modify_item(mf.id.clone(), "m:notes.txt".into(), None, Some("~WRL1.tmp".into()), None, None).unwrap_err());
        assert_eq!(k, SyncErrorKind::Ignored);
        assert!(mock.sync_item(mf.id.clone(), "m:notes.txt".into()).unwrap().is_none());
    }

    /// A folder kept in place, through the app's calls: the fetched file moves from the cache into the stand-in
    /// placeholder, and the host's anchor is kept.
    #[test]
    fn the_real_core_keeps_a_folder_in_place() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let docs = work.path().join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.txt"), b"hello").unwrap();
        let f = c.sync_add_folder_on_demand(docs.display().to_string()).unwrap();
        assert!(c.sync_hydrated(f.id.clone(), ROOT_ID.into(), String::new()).is_err(), "not kept in place yet, and the root is no file");
        // The host's sync root is the folder's place.
        std::fs::create_dir_all(&docs).unwrap();
        c.sync_set_in_place(f.id.clone(), true).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        let a = loop {
            if let Some(a) = c.sync_children(f.id.clone(), ROOT_ID.into(), None, 10).ok().and_then(|p| p.items.into_iter().find(|i| i.name == "a.txt")) {
                break a;
            }
            assert!(Instant::now() < end, "a.txt is not listed after 20 s");
            std::thread::sleep(Duration::from_millis(20));
        };
        let got = c.sync_fetch(f.id.clone(), a.id.clone(), 1000).unwrap();
        let cached = std::path::PathBuf::from(got.local_path.unwrap());
        std::fs::copy(&cached, docs.join("a.txt")).unwrap();
        let filled = c.sync_hydrated(f.id.clone(), a.id.clone(), a.content_version.clone()).unwrap();
        assert!(filled.in_place && !cached.exists(), "stored once");
        assert_eq!(c.sync_fetch(f.id.clone(), a.id.clone(), 1000).unwrap().local_path, None, "nothing in the cache to hand over");
        assert_eq!(c.sync_local_change(f.id.clone(), a.id.clone()).unwrap(), SyncLocalChange::Unchanged);
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(docs.join("a.txt"), b"hello, edited").unwrap();
        assert_eq!(c.sync_local_change(f.id.clone(), a.id.clone()).unwrap(), SyncLocalChange::Modified { base: Some(a.content_version.clone()) });
        assert_eq!(c.sync_host_anchor(f.id.clone()).unwrap(), None);
        c.sync_set_host_anchor(f.id.clone(), 42).unwrap();
        assert_eq!(c.sync_host_anchor(f.id.clone()).unwrap(), Some(42));
    }

    /// A real core with on-demand folder `Docs` kept in place, holding `edit.txt` (`text`), fetched and copied into
    /// its placeholder as the host fills one, before the host says so: the folder, the item, the placeholder and the
    /// core's copy in its cache.
    fn filled_in_place(c: &Core, work: &std::path::Path, text: &[u8]) -> (SyncFolder, SyncItem, std::path::PathBuf, std::path::PathBuf) {
        let docs = work.join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("edit.txt"), text).unwrap();
        let f = c.sync_add_folder_on_demand(docs.display().to_string()).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        c.sync_set_in_place(f.id.clone(), true).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        let a = loop {
            if let Some(a) = c.sync_children(f.id.clone(), ROOT_ID.into(), None, 10).ok().and_then(|p| p.items.into_iter().find(|i| i.name == "edit.txt")) {
                break a;
            }
            assert!(Instant::now() < end, "edit.txt is not listed after 20 s");
            std::thread::sleep(Duration::from_millis(20));
        };
        let cached = std::path::PathBuf::from(c.sync_fetch(f.id.clone(), a.id.clone(), 1000).unwrap().local_path.unwrap());
        let placeholder = docs.join("edit.txt");
        std::fs::copy(&cached, &placeholder).unwrap();
        (f, a, placeholder, cached)
    }

    /// Runs `program` on `path` (off the reading thread, with a deadline: one that waits for good fails instead of
    /// hanging the test) the first time the core reads `path` giving way during `call`; `call`'s answer, and what
    /// `program` returned (`None`: the core did not read it giving way).
    fn while_the_core_reads<T>(
        path: &std::path::Path,
        program: impl Fn(&std::path::Path) -> std::io::Result<()> + Send + Sync + 'static,
        call: impl FnOnce() -> T,
    ) -> (T, Option<Result<(), String>>) {
        let ran = Arc::new(std::sync::Mutex::new(None::<Result<(), String>>));
        let program = Arc::new(program);
        let (r, at) = (ran.clone(), path.to_path_buf());
        seedwell_platform::fs::test_while_reading(
            path,
            Some(Box::new(move || {
                let mut r = r.lock().unwrap();
                if r.is_some() {
                    return;
                }
                let (tx, rx) = std::sync::mpsc::channel();
                let (to, program) = (at.clone(), program.clone());
                std::thread::spawn(move || {
                    let _ = tx.send(program(&to).map_err(|e| format!("{e} ({:?})", e.raw_os_error())));
                });
                *r = Some(rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| Err("it still waits after 10 s".into())));
            })),
        );
        let out = call();
        seedwell_platform::fs::test_while_reading(path, None);
        let ran = ran.lock().unwrap().take();
        (out, ran)
    }

    /// The failure (Windows CI, `ondemandchanges`): a read fills a placeholder, the host tells the core
    /// (`sync_hydrated`, right after the last transfer, as `CloudHost.OnFetch` does), the core reads the placeholder to
    /// check it, and the user's program opens the file that moment to save it, sharing no reading (PowerShell's
    /// `Set-Content`): its open failed with "being used by another process". Acted out: the save lands between two of
    /// the core's reads of the placeholder (a file of several chunks). It must succeed; the call then fails `Changed`
    /// (it could not check the placeholder), and the save is the user's edit of the fetched version, not a conflict.
    #[test]
    fn a_save_the_moment_a_placeholder_is_filled_is_never_refused() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let text: Vec<u8> = (0..3_000_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let (f, a, placeholder, _) = filled_in_place(&c, work.path(), &text);
        // The program's save: write, truncate, sharing only writing (Windows).
        let save = |to: &std::path::Path| {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).truncate(true);
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 2);
            o.open(to).and_then(|mut f| std::io::Write::write_all(&mut f, b"edited at once"))
        };
        let (r, saved) = while_the_core_reads(&placeholder, save, || c.sync_hydrated(f.id.clone(), a.id.clone(), a.content_version.clone()));
        assert_eq!(saved, Some(Ok(())), "the save while the core read the placeholder (None: the core did not read it giving way)");
        assert!(matches!(r, Err(CoreError::OnDemand { kind: SyncErrorKind::Changed, .. })), "{r:?}");
        assert_eq!(std::fs::read(&placeholder).unwrap(), b"edited at once");
        assert_eq!(c.sync_local_change(f.id.clone(), a.id.clone()).unwrap(), SyncLocalChange::Modified { base: Some(a.content_version.clone()) });
    }

    /// The failure: a fill's check that could not finish with nothing changed (it gave way to a program that only read
    /// the file sharing nothing, such as the host's own look whether anyone has it open; or the file was saved again
    /// unchanged meanwhile) left the placeholder unadopted, and the file stayed in the core's cache as well: stored
    /// twice, for good. The host's next look (`sync_local_change`) finds it unchanged and adopts it.
    #[test]
    fn a_placeholder_whose_check_could_not_finish_is_adopted_at_the_next_look() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let text: Vec<u8> = (0..3_000_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let (f, a, placeholder, cached) = filled_in_place(&c, work.path(), &text);
        let same = text.clone();
        // Windows: a program that reads it sharing nothing (the core's read gives way to it). Elsewhere, where no
        // read gives way: the same bytes saved again.
        let program = move |at: &std::path::Path| -> std::io::Result<()> {
            #[cfg(windows)]
            {
                let _ = &same;
                let mut o = std::fs::OpenOptions::new();
                o.read(true);
                std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
                o.open(at).map(drop)
            }
            #[cfg(not(windows))]
            {
                std::fs::write(at, &same)
            }
        };
        let (r, ran) = while_the_core_reads(&placeholder, program, || c.sync_hydrated(f.id.clone(), a.id.clone(), a.content_version.clone()));
        assert_eq!(ran, Some(Ok(())), "the program while the core read the placeholder");
        assert!(matches!(r, Err(CoreError::OnDemand { kind: SyncErrorKind::Changed, .. })), "{r:?}");
        assert!(cached.exists(), "adopted although the check did not finish");
        assert_eq!(c.sync_local_change(f.id.clone(), a.id.clone()).unwrap(), SyncLocalChange::Unchanged);
        assert!(!cached.exists(), "stored twice: the core kept its copy of a placeholder that holds the version");
        assert!(c.sync_item(f.id.clone(), a.id.clone()).unwrap().is_some_and(|i| i.in_place));
        assert_eq!(std::fs::read(&placeholder).unwrap(), text);
    }

    /// Adding a folder of this computer on demand whose switch is refused takes the add back (its files stay where
    /// they are), so Start can be tried again.
    #[cfg(unix)]
    #[test]
    fn adding_on_demand_that_cannot_switch_adds_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let locked = work.path().join("Locked");
        let docs = locked.join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.txt"), b"mine").unwrap();
        // Its files cannot move out of their folder into Seedwell's storage: the switch fails.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = c.sync_add_folder_on_demand(docs.display().to_string());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert!(c.sync_snapshot().folders.is_empty(), "the add is taken back");
        assert_eq!(std::fs::read(docs.join("a.txt")).unwrap(), b"mine");
        // Tried again: added, on demand.
        assert!(c.sync_add_folder_on_demand(docs.display().to_string()).unwrap().on_demand);
    }

    /// The app's removal with the files to the Trash: an on-demand folder's go from its cache, under its name, never
    /// by way of its place (here one that cannot be written).
    #[cfg(unix)]
    #[test]
    fn the_app_moves_an_on_demand_folder_to_the_trash_from_its_cache() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let trash = work.path().join("Trash");
        std::fs::create_dir_all(&trash).unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::set_var("SEEDWELL_QA_TRASH_DIR", &trash);
        }
        let c = core(false, &work.path().join("state"));
        let locked = work.path().join("Locked");
        let docs = locked.join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.txt"), b"held here").unwrap();
        let f = c.sync_add_folder(docs.display().to_string()).unwrap();
        c.sync_set_on_demand(f.id.clone(), true, None).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let alert = c.sync_remove(f.id.clone(), true);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(alert.as_ref().is_ok_and(Option::is_none), "{alert:?}");
        assert_eq!(std::fs::read(trash.join("Docs/a.txt")).unwrap(), b"held here");
        assert!(c.sync_snapshot().folders.is_empty());
    }

    /// The failure (Windows, the PC's host): a file busy for now (written while the core copied it, or held by another
    /// program) reached the host as a plain `CoreError` with no kind, so the host had to try every core error again
    /// (bounded) and could not fail a lasting one at once. As the host calls it: adopting and changing a file that
    /// changes during every copy is `OnDemand { Busy }`, the same call once the writer stopped works, and a lasting
    /// error (no such file) is never `Busy`.
    #[test]
    fn a_busy_file_is_its_own_kind_and_works_when_offered_again() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let c = core(false, &work.path().join("state"));
        let docs = work.path().join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        let f = c.sync_add_folder(docs.display().to_string()).unwrap();
        let f = c.sync_set_on_demand(f.id.clone(), true, None).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while c.sync_children(f.id.clone(), ROOT_ID.into(), None, 100).is_err() {
            assert!(Instant::now() < end, "the folder did not open on demand");
            std::thread::sleep(Duration::from_millis(20));
        }
        let busy = |r: Result<SyncItem, CoreError>| matches!(r, Err(CoreError::OnDemand { kind: SyncErrorKind::Busy, .. }));
        let src = work.path().join("saving.txt");
        std::fs::write(&src, b"x").unwrap();
        let from = || Some(src.display().to_string());
        // A program saving it during every copy.
        let saving = |on: bool| {
            let f = src.clone();
            let hook: Option<Box<dyn FnMut(u32) + Send>> = on.then(|| Box::new(move |n: u32| std::fs::write(&f, vec![b'y'; n as usize + 2]).unwrap()) as _);
            seedwell_platform::fs::test_while_copying(&src, hook);
        };

        saving(true);
        let r = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "a.txt".into(), false, from());
        saving(false);
        assert!(busy(r.clone()), "a new file written during every copy: {r:?}");
        let a = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "a.txt".into(), false, from()).expect("offered again once saved");

        saving(true);
        let r = c.sync_modify_item(f.id.clone(), a.id.clone(), None, None, from(), Some(a.content_version.clone()));
        saving(false);
        assert!(busy(r.clone()), "a change written during every copy: {r:?}");
        std::fs::write(&src, b"saved").unwrap();
        let changed = c.sync_modify_item(f.id.clone(), a.id.clone(), None, None, from(), Some(a.content_version.clone())).expect("offered again once saved");
        assert_eq!(changed.size, 5);

        // Lasting: tried again, it would fail the same way.
        let gone = Some(work.path().join("no such file.txt").display().to_string());
        let r = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "b.txt".into(), false, gone);
        assert!(r.is_err() && !busy(r.clone()), "{r:?}");

        // Windows: another program holds it open with no sharing (a sharing violation, which std leaves uncategorized).
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let held = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&src).unwrap();
            let r = c.sync_create_item(f.id.clone(), ROOT_ID.into(), "c.txt".into(), false, from());
            assert!(busy(r.clone()), "held by another program: {r:?}");
            drop(held);
            c.sync_create_item(f.id.clone(), ROOT_ID.into(), "c.txt".into(), false, from()).expect("offered again once let go");
        }
    }

    /// Set in the copy of this test binary that [`the_cores_messages_reach_its_log_in_an_app_with_no_console`] starts:
    /// its state folder.
    const LOG_CHILD: &str = "SEEDWELL_FFI_TEST_CORE_LOG_STATE";

    /// An app whose standard error goes nowhere (a Windows app has no console; a Mac app started from the Finder
    /// writes to /dev/null) finds what the core says there in `<state>/logs/core.log`: here folder sync's word that
    /// the QA throttle is on (build 58 printed it where no Windows log saw it).
    #[test]
    fn the_cores_messages_reach_its_log_in_an_app_with_no_console() {
        let name = format!("{}::the_cores_messages_reach_its_log_in_an_app_with_no_console", module_path!().split_once("::").unwrap().1);
        if let Some(state) = std::env::var_os(LOG_CHILD) {
            // The copy: an app's standard error, then the core.
            seedwell_platform::proc::test_stderr_to_nowhere();
            let c = core(false, std::path::Path::new(&state));
            assert!(c.sync_snapshot().running);
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let state = work.path().join("state");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(LOG_CHILD, &state)
            .env("HOME", home.path())
            .env(seedwell_sync_net::limit::QA_LIMIT_LAN, "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "the copy failed: {}", String::from_utf8_lossy(&out.stdout));
        let log = std::fs::read_to_string(state.join("logs").join(crate::CORE_LOG)).unwrap_or_default();
        assert!(log.contains(&format!("Seedwell {} started (process ", env!("CARGO_PKG_VERSION"))), "{log}");
        assert!(log.contains("seedwell sync: QA: the speed limits apply to LAN sessions too"), "{log}");
    }
}
