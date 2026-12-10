//! The chooser of what to download (SPEC 7A.6) as a model every host draws (docs/CROSS-PLATFORM.md §1): the chooser
//! window, the notifier's checklist of a torrent that waits for a choice and the list under its row in the window
//! show one [`Chooser`] per torrent, so a tick in one shows in the others. Rust decides the list (the torrent's own
//! folders, a lone wrapper folder stepped into, every folder with a fold and a tri-state box), what the classification
//! adds to it (seasons, albums and the Extras group decide what starts ticked, the quick picks, the "In library"
//! badges and the words of the totals), the filter, every word and count, and what Start sends; the host draws the
//! [`ChooserPage`] and calls the methods its clicks and keys stand for.
//!
//! **Groups and folders.** The rows are the torrent's folders, never the groups: a torrent's own layout is what the user
//! knows and finds again on disk, and it holds every file, also those the classification put in no group. The groups
//! work on files, wherever those sit: "Latest season" ticks the last season's episodes in one folder or spread over
//! several, Extras are unticked wherever they are, and a folder that holds exactly one season or item says so in its
//! detail ("10 episodes", "1080p WEB-DL") and carries its badge. A torrent whose folders do not match its groups (all
//! episodes in one folder, a season split over two) still reads plainly: the folders as they are, the picks by
//! episode, the badge on every row whose files are all in the library.
//!
//! - [`Choices`]: the one chooser per torrent, loaded from the core, with Start, Cancel and the category change.
//! - [`Chooser`]: one torrent's ticks, folds, filter and quick pick; [`Chooser::page`] and [`Chooser::rows`] its view
//!   model, in windows of rows.
//! - [`held_actions`]: Cancel and Start of everything that is held or new, with their keys; Pause where it means
//!   something.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use seedwell_control::display;
use seedwell_platform::computer;

use crate::calls::{Polled, UI_WAIT};
use crate::file_list::{FileFilterField, FileListButton, FILTER_FROM, MENU_OPEN_LIMIT};
use crate::files::{search_fold, FileCheck, SearchQuery, Tree};
use crate::held::{cancel_help, choice_default_files, written_bytes, CancelNote};
use crate::row_text::category_label;
use crate::types::{
    AvailabilityProbeInfo, AvailabilityProbeState, Category, ChoiceFileInfo, ChoiceGroupInfo, ChoiceGroupKind, ChoiceInfo, ChoiceItemInfo,
    CoreError, FilePriority, FilePriorityChange, TorrentFile,
};
use crate::Core;

// MARK: Cancel and Start

/// A key that presses a button of [`HeldActions`] while its block owns the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HeldKey {
    /// Return (Enter): Start.
    Return,
    /// Escape: Cancel.
    Escape,
    /// Shift-Escape: Cancel, keeping the `.torrent` file.
    ShiftEscape,
}

/// A button of [`HeldActions`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HeldAction {
    pub title: String,
    pub help: String,
    pub enabled: bool,
    /// The keys that press it; empty unless its block owns the keys.
    pub keys: Vec<HeldKey>,
}

/// Cancel's Shift variant: it keeps the `.torrent` file. The caption shows under Cancel while Shift is held.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HeldKeepFile {
    /// "Keep .torrent file".
    pub caption: String,
    /// The keys that cancel and keep the file (⇧Esc); empty unless the block owns the keys.
    pub keys: Vec<HeldKey>,
}

/// The two actions of everything that is held or new (SPEC 7A.6): **Cancel** and **Start**, the same words everywhere.
/// Return is Start, Escape is Cancel and Shift-Escape is Cancel keeping the `.torrent` file, for the one block that owns
/// the keys. Each host keeps its own button order (the Mac: Cancel, then Start, the default, at the right).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HeldActions {
    /// Cancel: removes the torrent (`Core::cancel_held`, its `.torrent` file to the Trash).
    pub cancel: HeldAction,
    /// Present only when there is a `.torrent` file to keep: Shift held, Cancel keeps it (`cancel_held(id, true)`).
    pub keep_file: Option<HeldKeepFile>,
    /// Start: `None` where there is nothing to start yet (a magnet link fetching its files).
    pub start: Option<HeldAction>,
    /// Pause: decide later. The torrent stays held (nothing downloads, announces or connects; a countdown stops) and
    /// what showed it is put away: the notifier's block, the chooser window. It waits in Downloads and the menu with
    /// "Choose what to download…". Drawn at the leading edge of the bottom line, no key. `None` where it would do
    /// nothing different from leaving the torrent alone (a row in the window, a menu).
    pub pause: Option<HeldAction>,
}

const CANCEL: &str = "Cancel";
const START: &str = "Start";
const PAUSE: &str = "Pause";
const KEEP_FILE: &str = "Keep .torrent file";

/// Pause, with its tooltip (no key: Escape is Cancel).
pub(crate) fn pause_action(help: &str) -> HeldAction {
    HeldAction { title: PAUSE.into(), help: help.into(), enabled: true, keys: Vec::new() }
}

/// Pause in the chooser window of a torrent that waits for a choice.
const WINDOW_PAUSE_HELP: &str = "Decide later: close this and leave the torrent waiting, without downloading. Choose it from the menu or the main window";

/// Cancel and Start of a held torrent: `has_source_file` gives Cancel its Shift variant, `active` the keys (the block
/// that owns Return and Escape), `can_start` enables Start and `start_help` is its tooltip.
#[uniffi::export]
pub fn held_actions(has_source_file: bool, active: bool, can_start: bool, start_help: String) -> HeldActions {
    held(has_source_file, active, Some((can_start, start_help)))
}

pub(crate) fn held(has_source_file: bool, active: bool, start: Option<(bool, String)>) -> HeldActions {
    let keys = |k: HeldKey| if active { vec![k] } else { Vec::new() };
    HeldActions {
        cancel: HeldAction { title: CANCEL.into(), help: cancel_help(has_source_file), enabled: true, keys: keys(HeldKey::Escape) },
        keep_file: has_source_file.then(|| HeldKeepFile { caption: KEEP_FILE.into(), keys: keys(HeldKey::ShiftEscape) }),
        start: start.map(|(enabled, help)| HeldAction { title: START.into(), help, enabled, keys: keys(HeldKey::Return) }),
        pause: None,
    }
}

// MARK: The view model

/// A quick pick of the chooser: what to tick in one click.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChooserPick {
    /// "All": every file but the Extras.
    All,
    /// "What I don't have": every file of the items the library does not have (the Extras aside).
    Missing,
    /// "Latest season": the files of the last season, wherever they sit in the torrent's folders.
    Latest,
}

fn pick_title(p: ChooserPick) -> &'static str {
    match p {
        ChooserPick::All => "All",
        ChooserPick::Missing => "What I don't have",
        ChooserPick::Latest => "Latest season",
    }
}

/// A quick pick's button.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChooserPickButton {
    pub pick: ChooserPick,
    pub title: String,
    pub help: String,
    /// The ticks are this pick's (drawn as the chosen segment).
    pub selected: bool,
}

/// A category in a menu of categories, the current one checked.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CategoryChoice {
    pub category: Category,
    pub title: String,
    pub checked: bool,
}

/// Every category, in the order the menus list them, `current` checked.
#[uniffi::export]
pub fn category_choices(current: Category) -> Vec<CategoryChoice> {
    use Category::*;
    [Movie, Tv, Music, Audiobook, Book, Software, Game, Other]
        .into_iter()
        .map(|c| CategoryChoice { category: c, title: category_label(c), checked: c == current })
        .collect()
}

/// A line of the rule card: a quiet label and its value ("Rule " **Y – seed to 1.0**).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChooserLine {
    pub label: String,
    pub value: String,
    /// The value is drawn in a heavier weight (the rule's name).
    pub emphasized: bool,
}

/// One row of the list: a folder of the torrent or one of its files, at its depth in the torrent's own folders.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChooserRow {
    /// Stable for the chooser's life (the same files keep it through a category change): what `toggle` and
    /// `toggle_folded` take.
    pub id: String,
    /// The depth below the list's top level (a lone wrapper folder is stepped into).
    pub level: u32,
    /// How many steps the row is indented: `level`, capped (at 5) so a deep tree never pushes the names off.
    pub indent: u32,
    pub title: String,
    /// The title without the start it shares with the rows beside it, after "…" ("…S01E02.1080p.WEB-DL.mkv" beside
    /// "…S01E01…"), for a host that cannot fit `title`: it keeps the part that tells siblings apart (cut in the middle
    /// only when even this does not fit). Empty when the title has no such shared start.
    pub short_title: String,
    /// What the row stands for when it is exactly one season or item of the torrent ("10 episodes", "1080p WEB-DL ·
    /// for this Mac"); empty for none.
    pub detail: String,
    /// "4.3 GB".
    pub size: String,
    /// "In library" or "Other quality", drawn as a green badge: every file below is in the library; `None` for none.
    pub badge: Option<String>,
    pub check: FileCheck,
    /// The check's tooltip: "Skip this" or "Download this" (a folder while a filter is on: its matching files).
    pub check_help: String,
    /// What a screen reader says of the check: "checked", "partly checked", "unchecked".
    pub check_value: String,
    /// Drawn in the secondary colour: in the library and not ticked, or only Extras.
    pub dimmed: bool,
    /// A folder: it has a fold chevron.
    pub foldable: bool,
    /// Its contents are shown under it.
    pub open: bool,
    /// The chevron's tooltip ("Hide the contents" / "Show the contents") and its screen reader name ("Collapse" /
    /// "Expand"); empty when not `foldable`.
    pub fold_help: String,
    pub fold_label: String,
    /// The keyboard cursor of the checklist is on it (Space ticks it, ↑ ↓ move it).
    pub cursor: bool,
}

/// The "Select all / none" line of the checklist: one box for every file (every matching file while a filter is on).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChooserAll {
    pub check: FileCheck,
    /// "Select none" when everything is ticked, else "Select all".
    pub title: String,
    pub help: String,
    /// The box's own tooltip and what a screen reader says of it, as a row's.
    pub check_help: String,
    pub check_value: String,
}

/// The chooser of one torrent as every host draws it: the header, the category card with its Change menu, the rule
/// card, the notice, the quick picks, the filter, the rows, the totals and the buttons. The notifier's checklist and
/// the window's list under a held row draw the filter, `rows`, `all`, `selected_line` and `space_note`; the chooser
/// window draws all of it.
///
/// The list is a tree of the torrent's own folders and can hold 200 000 files: `rows` is a window of `row_count` rows
/// from `rows_from` ([`Chooser::page`]), and a host with a lazy list asks for the rows it draws ([`Chooser::rows`]),
/// in fixed-height rows, reading them again when `revision` moved.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ChooserPage {
    pub torrent_id: String,
    /// "Choose what to download" (a held torrent) or "Choose files" (a running one's Files…).
    pub origin: String,
    /// The release name.
    pub name: String,
    /// "212 GB · 58 files · tracker-y.net".
    pub summary: String,
    pub category: Category,
    /// "TV · Fallen Kingdom"; "Reality · Below Deck" when it is in a content group.
    pub category_title: String,
    /// The content group's icon id (`content_icons`), drawn instead of the category's symbol.
    #[uniffi(default = None)]
    pub category_icon: Option<String>,
    /// "98% confident".
    pub category_detail: String,
    /// The classifier is unsure: the card is drawn in the warning colour, the notice with a question mark.
    pub unsure: bool,
    /// The card's menu button: "Change", its tooltip and the categories.
    pub change_title: String,
    pub change_help: String,
    pub categories: Vec<CategoryChoice>,
    /// The rule card's lines (Rule, Saves to, Then); empty: no card.
    pub rule_lines: Vec<ChooserLine>,
    /// Why it asks ("Seasons 1 and 2 are already in …"); `None` for nothing.
    pub notice: Option<String>,
    /// The quick picks; empty when there is only one (no segmented control then).
    pub picks: Vec<ChooserPickButton>,
    /// The filter field at the top of the list (the window's file list's: "Filter files"), for a list of more than 20
    /// files or while a filter is on; `None`: no field.
    pub filter: Option<FileFilterField>,
    /// "Check Availability" / "Checking…" / "Recheck" button: triggers a read-only peer bitfield
    /// probe (`Core::probe_availability`) without downloading anything.
    #[uniffi(default = None)]
    pub availability_check: Option<FileListButton>,
    /// Short summary of the latest availability probe (e.g. "3 of 10 files available (4 peers)",
    /// "No peers from tracker").
    #[uniffi(default = None)]
    pub availability_note: Option<String>,
    /// "Available Only" / "Show Unavailable" filter button (`Chooser::toggle_available_only`),
    /// shown once an availability probe finds some files without 100% peer coverage.
    #[uniffi(default = None)]
    pub available_only: Option<FileListButton>,
    /// A window of the rows (`view`: the first 500).
    pub rows: Vec<ChooserRow>,
    /// Where `rows` starts in the list, and how many rows the list has now (the folds and the filter applied).
    pub rows_from: u32,
    pub row_count: u32,
    /// "No files match." while the filter shows nothing.
    pub empty: Option<String>,
    /// The row the keyboard cursor is on, to keep it in view.
    pub cursor_row: Option<u32>,
    pub all: ChooserAll,
    /// "1 season + 2 episodes · 86.0 GB · 412 GB free".
    pub totals_line: String,
    /// "126 GB of 212 GB" (the checklist's line). It counts every tick, the filter aside.
    pub selected_line: String,
    /// More is ticked than there is room for, or nothing is ticked because the whole torrent does not fit: the totals
    /// are drawn in the warning colour with `space_warning` ("Not enough space") beside them, the checklist with
    /// `space_note` under it.
    pub not_enough_space: bool,
    pub space_warning: String,
    pub space_note: String,
    /// The torrent waits for this choice (Pause, Cancel and Start) rather than a running one's Files… (Cancel and
    /// Download).
    pub awaiting: bool,
    /// The chooser window's buttons. Awaiting: Pause, Cancel and Start ([`held_actions`], the window owns the keys).
    /// Else Cancel closes without a change and the primary button ("Download") sends the ticks.
    pub buttons: HeldActions,
    /// Something is ticked: Start (Download) can send it.
    pub can_confirm: bool,
    /// How many files are ticked, and which folders are open, by name (QA's state line).
    pub checked_count: u32,
    pub open_groups: Vec<String>,
    /// Moves with every change of this chooser (a tick, a fold, the filter): rows read before are stale.
    pub revision: u64,
}

// MARK: The model

/// Every chooser's revisions come from one counter: no two states of any choosers share one, so a host's rows kept by
/// torrent and revision never stand for another chooser (or for the same torrent's chooser made anew).
static REVISIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_revision() -> u64 {
    REVISIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// No item, or rows a host gets from [`Chooser::view`] at most (a host that draws every row it is given; a lazy list
/// asks [`Chooser::rows`] for the rows it shows).
const NONE: u32 = u32::MAX;
const VIEW_ROWS: u32 = 500;
/// A row is indented one step per level down to this depth, and no further.
const MAX_INDENT: u32 = 5;
const IN_LIBRARY: &str = "In library";
const OTHER_QUALITY: &str = "Other quality";
const NO_MATCH: &str = "No files match.";

/// A group of the classification: a season, an album, the Extras.
#[derive(Debug)]
struct Group {
    kind: ChoiceGroupKind,
    /// "10 episodes": a folder that holds exactly this group says it.
    detail: String,
    /// Its items stand alone (a collection's films, a torrent of other things): each counts as one in the totals.
    flat: bool,
    /// Its files the list shows.
    files: u32,
}

/// An item of the classification: an episode, a film, an album, a build.
#[derive(Debug)]
struct Item {
    group: usize,
    /// "1080p WEB-DL · for this Mac": the file or folder that holds exactly this item says it.
    detail: String,
    /// In the library, at this or another quality.
    in_library: bool,
    /// In the library at this quality.
    exact: bool,
    /// Its files the list shows.
    listed: u32,
    /// Its biggest file's node (the video of an episode with its subtitles): the file row that says the item's detail.
    primary: usize,
}

impl Item {
    fn is_full(&self, on: u32) -> bool {
        self.listed > 0 && on == self.listed
    }
}

/// What a node shows besides its name and size, worked out once from the items its files belong to.
#[derive(Clone, Debug, Default)]
struct Mark {
    detail: String,
    badge: Option<&'static str>,
    /// Only Extras below.
    extras: bool,
}

/// The filter of the list: the files whose path (below the list's top) holds the text, the folders above them open
/// unless the user closed one meanwhile.
#[derive(Debug, Default)]
struct Filter {
    /// As typed (the field shows it).
    text: String,
    /// Parsed include/exclude terms ([`SearchQuery`]); inactive: no filter.
    query: SearchQuery,
    /// Hide files whose pieces are not 100% available according to the latest availability probe.
    only_available: bool,
    /// The matching files, as positions in `State::file_nodes`.
    matched: Vec<usize>,
    /// Per node: the matching files at or below it, and how many of them are ticked.
    total: Vec<u32>,
    on: Vec<u32>,
    /// Folders the user closed while this filter is on; clearing the filter brings the folds back as they were.
    closed: HashSet<usize>,
    /// The paths the keystroke that made this filter looked in, counted as it looks (tests: a narrowing one looks only
    /// among the last matches).
    #[cfg(test)]
    searched: usize,
}

impl Filter {
    fn active(&self) -> bool {
        self.query.is_active() || self.only_available
    }
}

#[derive(Debug)]
struct State {
    torrent_id: String,
    origin: String,
    name: String,
    summary: String,
    category: Category,
    category_title: String,
    category_icon: Option<String>,
    category_detail: String,
    notice: Option<String>,
    destination: String,
    rule_name: String,
    then_line: String,
    free_space: u64,
    /// The bytes the torrent writes (its files without the padding): the one size the space rule compares
    /// ([`crate::held::written_bytes`]).
    written: u64,
    unit: (&'static str, &'static str),
    child_unit: (&'static str, &'static str),
    picks: Vec<ChooserPick>,
    file_count: u32,
    awaiting: bool,
    unsure: bool,
    groups: Vec<Group>,
    items: Vec<Item>,
    /// The item of each torrent file (`NONE`: in none).
    file_item: Vec<u32>,
    /// The torrent's folders and files ([`crate::files`], the window's tree); a skipped file is an unticked one.
    tree: Tree,
    /// The node whose children are the list's top level: a lone wrapper folder is stepped into, as in the menu.
    start: usize,
    /// Every file node, in node order.
    file_nodes: Vec<usize>,
    marks: Vec<Mark>,
    /// Per folder: how many bytes its children's names share at the start, cut after a separator (0: none worth
    /// leaving out).
    shared: Vec<u32>,
    open: HashSet<usize>,
    pick: Option<ChooserPick>,
    /// The user ticked or unticked something (or took a pick): a category change keeps their ticks then.
    edited: bool,
    cursor: Option<usize>,
    filter: Filter,
    /// Each file's path below the list's top as the filter compares it (made at the first filter; by `file_nodes`).
    folded: Vec<String>,
    /// The list as drawn now, node and level; made again when a fold or the filter changes, not for a tick.
    visible: Vec<(usize, u32)>,
    /// Ticked files per item (the totals' words), counted again after every change of the ticks.
    item_on: Vec<u32>,
    /// Latest read-only peer availability probe result for this torrent.
    probe: AvailabilityProbeInfo,
    revision: u64,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `path` written with `~` for the home folder `home` (a Unix habit; Windows keeps the full path).
pub(crate) fn shown_in(path: &str, home: Option<&str>) -> String {
    if cfg!(unix)
        && let Some(home) = home.map(|h| h.trim_end_matches('/')).filter(|h| !h.is_empty())
    {
        if path == home {
            return "~".into();
        }
        if let Some(rest) = path.strip_prefix(home).filter(|r| r.starts_with('/')) {
            return format!("~{rest}");
        }
    }
    path.into()
}

pub(crate) fn home() -> Option<String> {
    seedwell_platform::dirs::home().map(|h| h.display().to_string())
}

fn priority(on: bool) -> FilePriority {
    if on { FilePriority::Normal } else { FilePriority::Skip }
}

fn tri(total: u32, on: u32) -> FileCheck {
    if on == 0 {
        FileCheck::Off
    } else if on >= total {
        FileCheck::On
    } else {
        FileCheck::Mixed
    }
}

fn item_detail(i: &ChoiceItemInfo) -> String {
    let mut detail = i.quality.clone().unwrap_or_default();
    if i.this_mac {
        let here = concat!("for this ", computer!());
        detail = if detail.is_empty() { here.into() } else { format!("{detail} · {here}") };
    }
    detail
}

/// The files the list shows, as the window's tree takes them: the engine's paths (padding left out), or, when the
/// engine gave none, a folder per group with its items in it (a collection's items stand alone).
fn tree_files(info: &ChoiceInfo, flat: &[bool]) -> Vec<TorrentFile> {
    let file = |index: u32, path: String, length: u64| TorrentFile {
        index,
        path,
        disk_path: String::new(),
        name: String::new(),
        length,
        done: 0,
        uploaded: 0,
        wanted: false,
        priority: FilePriority::Skip,
        is_video: false,
        is_mp4_family: false,
        availability_pct: None,
    };
    if !info.files.is_empty() {
        return info
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.padding)
            .map(|(i, f)| file(i as u32, f.path.clone(), f.bytes))
            .collect();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (g, flat) in info.groups.iter().zip(flat) {
        for it in &g.items {
            let base = if *flat { it.label.clone() } else { format!("{}/{}", g.label, it.label) };
            let share = it.bytes / it.files.len().max(1) as u64;
            for (k, &f) in it.files.iter().enumerate() {
                if f >= info.file_count || !seen.insert(f) {
                    continue;
                }
                let path = if it.files.len() == 1 { base.clone() } else { format!("{base}/{}", k + 1) };
                out.push(file(f, path, share));
            }
        }
    }
    out
}

/// Each node's detail, badge and dimming from the items of its files (and each group's and item's listed files).
fn marks(tree: &Tree, groups: &mut [Group], items: &mut [Item], file_item: &[u32]) -> Vec<Mark> {
    const UNSET: u32 = u32::MAX - 1;
    const MIXED: u32 = u32::MAX;
    let n = tree.len();
    let (mut exact, mut present, mut extras) = (vec![0u32; n], vec![0u32; n], vec![0u32; n]);
    let (mut item, mut group) = (vec![UNSET; n], vec![UNSET; n]);
    for id in 1..n {
        let Some(f) = tree.file_index(id) else { continue };
        match file_item.get(f as usize).copied().filter(|&i| i != NONE) {
            Some(i) => {
                let it = &mut items[i as usize];
                it.listed += 1;
                if it.primary == 0 || tree.length(id) > tree.length(it.primary) {
                    it.primary = id;
                }
                let g = &mut groups[it.group];
                g.files += 1;
                exact[id] = u32::from(it.exact);
                present[id] = u32::from(it.in_library);
                extras[id] = u32::from(g.kind == ChoiceGroupKind::Extras);
                item[id] = i;
                group[id] = it.group as u32;
            }
            None => {
                item[id] = MIXED;
                group[id] = MIXED;
            }
        }
    }
    let merge = |a: u32, b: u32| if a == UNSET { b } else if b == UNSET || a == b { a } else { MIXED };
    for id in (1..n).rev() {
        let p = tree.parent(id);
        exact[p] += exact[id];
        present[p] += present[id];
        extras[p] += extras[id];
        item[p] = merge(item[p], item[id]);
        group[p] = merge(group[p], group[id]);
    }
    let real = |v: u32| (v < UNSET).then_some(v as usize);
    (0..n)
        .map(|id| {
            let (files, _) = tree.counts(id);
            // A folder that is exactly one item, or the item's main file, says the item's detail; a folder that is
            // exactly one season (album, …) says the group's.
            let detail = match (real(item[id]), real(group[id])) {
                (Some(i), _) if (tree.is_folder(id) && items[i].listed == files) || items[i].primary == id => items[i].detail.clone(),
                (_, Some(g)) if tree.is_folder(id) && !groups[g].flat && groups[g].files == files => groups[g].detail.clone(),
                _ => String::new(),
            };
            let badge = (files > 0 && present[id] == files).then_some(if exact[id] == files { IN_LIBRARY } else { OTHER_QUALITY });
            Mark { detail, badge, extras: files > 0 && extras[id] == files }
        })
        .collect()
}

/// The shortest shared start worth leaving out of sibling names.
const MIN_SHARED: usize = 6;

/// Per folder, the start its files' names share (two at least), cut back to just after a separator so a word is
/// never split ("Night.Harbor." of "Night.Harbor.S01E01…" and "Night.Harbor.S01E02…", not "Night.Harbor.S01E0"); 0
/// when shorter than [`MIN_SHARED`]. The separators are ASCII, so the cut is always on a character boundary.
fn shared_starts(tree: &Tree) -> Vec<u32> {
    let is_sep = |b: u8| matches!(b, b'.' | b' ' | b'-' | b'_' | b'(' | b'[' | b'/');
    (0..tree.len())
        .map(|id| {
            // Its files: folders beside them have names of their own ("Subs", "Extras").
            let kids: Vec<usize> = tree.children(id).iter().copied().filter(|&k| !tree.is_folder(k)).collect();
            if !tree.is_folder(id) || kids.len() < 2 {
                return 0;
            }
            let first = tree.name(kids[0]).as_bytes();
            let mut n = first.len();
            for &k in &kids[1..] {
                let b = tree.name(k).as_bytes();
                n = n.min(first.iter().zip(b).take_while(|(x, y)| x == y).count());
                if n < MIN_SHARED {
                    return 0;
                }
            }
            let cut = first[..n].iter().rposition(|&b| is_sep(b)).map_or(0, |i| i + 1);
            if cut >= MIN_SHARED { cut as u32 } else { 0 }
        })
        .collect()
}

impl State {
    /// The chooser of what the engine found (`info`), ticked as the engine preselected; `origin` is its header line.
    fn new(info: &ChoiceInfo, origin: &str, home: Option<&str>) -> State {
        // A torrent classified Other has no albums or seasons: its items stand alone.
        let generic = info.category == Category::Other;
        let n_files = info.file_count as usize;
        let mut groups = Vec::new();
        let mut items = Vec::new();
        let mut file_item = vec![NONE; n_files];
        let mut preselected = vec![false; n_files];
        for (gi, g) in info.groups.iter().enumerate() {
            let flat = (generic && g.kind != ChoiceGroupKind::Extras && g.kind != ChoiceGroupKind::Other)
                || matches!(g.kind, ChoiceGroupKind::Collection | ChoiceGroupKind::Other);
            let n = g.items.len();
            let detail = match g.kind {
                ChoiceGroupKind::Extras => "samples, featurettes, .nfo".into(),
                ChoiceGroupKind::Season | ChoiceGroupKind::Specials => plural(n, "episode", "episodes"),
                _ => plural(n, "item", "items"),
            };
            groups.push(Group { kind: g.kind, detail, flat, files: 0 });
            for i in &g.items {
                let at = items.len() as u32;
                for &f in &i.files {
                    if let Some(slot) = file_item.get_mut(f as usize).filter(|s| **s == NONE) {
                        *slot = at;
                    }
                    if let Some(p) = preselected.get_mut(f as usize) {
                        *p |= i.selected;
                    }
                }
                items.push(Item { group: gi, detail: item_detail(i), in_library: i.in_library || i.other_quality, exact: i.in_library, listed: 0, primary: 0 });
            }
        }
        let unit = if generic {
            ("Item", "Items")
        } else {
            match info.structure.as_str() {
                "tv" => ("Season", "Seasons"),
                "movies" => ("Movie", "Movies"),
                "music" => ("Album", "Albums"),
                "books" | "audiobooks" => ("Title", "Titles"),
                "software" => ("Build", "Builds"),
                _ => ("Item", "Items"),
            }
        };
        let child_unit = match info.structure.as_str() {
            "tv" => ("Episode", "Episodes"),
            "music" => ("Track", "Tracks"),
            _ => ("File", "Files"),
        };
        let title = if info.display_name.is_empty() { &info.name } else { &info.display_name };
        let mut picks = vec![ChooserPick::All];
        if items.iter().any(|i| i.in_library) || info.library_checked {
            picks.push(ChooserPick::Missing);
        }
        if info.structure == "tv" {
            picks.push(ChooserPick::Latest);
        }
        let mut summary = vec![display::bytes(info.total_bytes), plural(info.file_count as usize, "file", "files")];
        if !info.tracker.is_empty() {
            summary.push(info.tracker.clone());
        }
        let destination = match info.destination.as_deref() {
            None | Some("") => "the download folder".into(),
            Some(d) => shown_in(d, home),
        };
        let flat: Vec<bool> = groups.iter().map(|g| g.flat).collect();
        let tree = Tree::new(&tree_files(info, &flat), 0);
        let marks = marks(&tree, &mut groups, &mut items, &file_item);
        let file_nodes: Vec<usize> = (1..tree.len()).filter(|&n| !tree.is_folder(n)).collect();
        let open = tree.menu_initially_open(MENU_OPEN_LIMIT).into_iter().collect();
        let shared = shared_starts(&tree);
        let mut s = State {
            torrent_id: info.id.clone(),
            origin: origin.into(),
            name: info.name.clone(),
            summary: summary.join(" · "),
            category: info.category,
            category_title: format!("{} · {title}", crate::row_text::kind_label(info.category, info.content.as_ref())),
            category_icon: info.content.as_ref().map(|g| g.icon.clone()),
            category_detail: match &info.content {
                // The group shows first; the content type it was detected as stays in view.
                Some(_) => format!("{} · {}% confident", category_label(info.category), (info.confidence * 100.0).round() as i64),
                None => format!("{}% confident", (info.confidence * 100.0).round() as i64),
            },
            notice: (!info.reasons.is_empty()).then(|| info.reasons.join(" ")),
            destination,
            rule_name: info.rule_name.clone(),
            then_line: info.then_text.clone(),
            free_space: info.free_bytes.unwrap_or(u64::MAX / 2),
            written: written_bytes(info),
            unit,
            child_unit,
            picks,
            file_count: info.file_count,
            awaiting: info.awaiting,
            unsure: info.unsure,
            item_on: vec![0; items.len()],
            groups,
            items,
            file_item,
            start: tree.menu_start(),
            tree,
            file_nodes,
            shared,
            marks,
            open,
            pick: None,
            edited: false,
            cursor: None,
            filter: Filter::default(),
            folded: Vec::new(),
            visible: Vec::new(),
            probe: AvailabilityProbeInfo::default(),
            revision: next_revision(),
        };
        // (Counted once from the tree as it came; each change of the ticks moves the counts from there.)
        s.recount();
        s.tick_files(&preselected);
        s.relayout();
        s
    }

    fn item_of(&self, node: usize) -> Option<usize> {
        let f = self.tree.file_index(node)?;
        self.file_item.get(f as usize).copied().filter(|&i| i != NONE).map(|i| i as usize)
    }

    /// A node's box: its files' ticks (while a filter is on, its matching files').
    fn check(&self, node: usize) -> FileCheck {
        let (total, on) = if self.filter.active() { (self.filter.total[node], self.filter.on[node]) } else { self.tree.counts(node) };
        tri(total, on)
    }

    fn all_check(&self) -> FileCheck {
        self.check(0)
    }

    /// The files a click on `node` acts on: every file below it, or the matching ones while a filter is on.
    fn targets(&self, node: usize) -> Vec<usize> {
        let mut files = self.tree.file_nodes(&[node]);
        if self.filter.active() {
            files.retain(|&n| self.filter.total[n] > 0);
        }
        files
    }

    /// Ticks (`on`) or unticks the file nodes `files`.
    fn set_files(&mut self, files: &[usize], on: bool) {
        let changes: Vec<FilePriorityChange> = files
            .iter()
            .filter_map(|&n| {
                let index = self.tree.file_index(n)?;
                (self.tree.is_wanted(n) != on).then_some(FilePriorityChange { index, priority: priority(on) })
            })
            .collect();
        self.apply(&changes);
    }

    /// Changes the ticks (`changes`: each a file whose tick changes). Costs those files and the folders above them, not
    /// the whole torrent: the items' counts move by these files only (the filter's are counted again while it is on).
    fn apply(&mut self, changes: &[FilePriorityChange]) {
        for c in changes {
            let Some(i) = self.file_item.get(c.index as usize).copied().filter(|&i| i != NONE) else { continue };
            let on = &mut self.item_on[i as usize];
            *on = if c.priority == FilePriority::Skip { on.saturating_sub(1) } else { *on + 1 };
        }
        self.tree.apply(changes);
        if self.filter.active() {
            self.count_matches();
        }
        self.revision = next_revision();
    }

    /// The counts that follow the ticks: per item, and the filter's.
    fn recount(&mut self) {
        let mut on = vec![0u32; self.items.len()];
        for &n in &self.file_nodes {
            if self.tree.is_wanted(n)
                && let Some(i) = self.item_of(n)
            {
                on[i] += 1;
            }
        }
        self.item_on = on;
        if self.filter.active() {
            self.count_matches();
        }
    }

    /// Ticks exactly the files `files` wants (one flag per torrent file index); the quick pick is the one these ticks
    /// are, if any.
    fn tick_files(&mut self, files: &[bool]) {
        let changes: Vec<FilePriorityChange> = self
            .file_nodes
            .iter()
            .filter_map(|&n| {
                let index = self.tree.file_index(n)?;
                let on = files.get(index as usize).copied().unwrap_or(false);
                (on != self.tree.is_wanted(n)).then_some(FilePriorityChange { index, priority: priority(on) })
            })
            .collect();
        self.apply(&changes);
        self.pick = self.matching_pick();
    }

    fn toggle(&mut self, node: usize) {
        if node == 0 || node >= self.tree.len() {
            return;
        }
        let files = self.targets(node);
        let on = !files.iter().all(|&n| self.tree.is_wanted(n));
        self.set_files(&files, on);
        self.pick = None;
        self.edited = true;
    }

    fn set_all(&mut self, on: bool) {
        let files = self.targets(0);
        self.set_files(&files, on);
        self.pick = None;
        self.edited = true;
    }

    fn is_open(&self, node: usize) -> bool {
        if self.filter.active() { !self.filter.closed.contains(&node) } else { self.open.contains(&node) }
    }

    /// A folder's chevron: shows or hides what is in it (while a filter is on, only for this filter). The ticks never
    /// change.
    fn toggle_folded(&mut self, node: usize) {
        if node == 0 || node >= self.tree.len() || !self.tree.is_folder(node) {
            return;
        }
        let set = if self.filter.active() { &mut self.filter.closed } else { &mut self.open };
        if !set.remove(&node) {
            set.insert(node);
        }
        self.relayout();
        self.revision = next_revision();
    }

    /// The rows as drawn: the open folders' contents, and while a filter is on only the matching files and the
    /// folders above them.
    fn relayout(&mut self) {
        let filtering = self.filter.active();
        let mut out = Vec::new();
        let mut stack: Vec<(usize, u32)> = self.tree.children(self.start).iter().rev().map(|&c| (c, 0)).collect();
        while let Some((n, level)) = stack.pop() {
            if filtering && self.filter.total[n] == 0 {
                continue;
            }
            out.push((n, level));
            if self.tree.is_folder(n) && self.is_open(n) {
                stack.extend(self.tree.children(n).iter().rev().map(|&c| (c, level + 1)));
            }
        }
        self.visible = out;
    }

    /// A node's path below the list's top level (what the filter looks in: not the wrapper folder stepped into).
    fn below_start(&self, node: usize) -> &str {
        let p = self.tree.path(node);
        if self.start == 0 {
            return p;
        }
        p.strip_prefix(self.tree.path(self.start)).and_then(|r| r.strip_prefix('/')).unwrap_or(p)
    }

    /// Availability percentage (`0..=100`) of file node `node` from the latest probe, if known.
    fn file_availability_pct(&self, node: usize) -> Option<u8> {
        if self.probe.peers_answered == 0 || self.probe.files.is_empty() {
            return None;
        }
        let idx = self.tree.file_index(node)? as usize;
        self.probe.files.get(idx).copied()
    }

    fn node_available(&self, node: usize) -> bool {
        self.file_availability_pct(node).is_none_or(|p| p == 100)
    }

    /// The filter field's text: the files whose path satisfies the query (include terms and `-exclude`
    /// terms, case and accents aside, [`SearchQuery`]) show, with their folders open. Narrowing
    /// keystrokes look only among the last matches.
    fn set_filter(&mut self, text: &str) {
        let query = SearchQuery::parse(text);
        if query == self.filter.query {
            if self.filter.text != text {
                self.filter.text = text.into();
                self.revision = next_revision();
            }
            return;
        }
        let prev_query = std::mem::take(&mut self.filter.query);
        self.filter.text = text.into();
        self.filter.query = query;
        self.rebuild_filter(Some(&prev_query));
        self.relayout();
        self.revision = next_revision();
    }

    fn rebuild_filter(&mut self, prev_query: Option<&SearchQuery>) {
        let only_avail = self.filter.only_available;
        if !self.filter.query.is_active() && !only_avail {
            self.filter.matched.clear();
            self.filter.total.clear();
            self.filter.on.clear();
            self.filter.closed.clear();
            return;
        }
        if self.filter.query.is_active() && self.folded.is_empty() {
            self.folded = self.file_nodes.iter().map(|&n| search_fold(self.below_start(n))).collect();
        }
        let narrowing = prev_query.is_some_and(|p| self.filter.query.narrows(p));
        // Each path looked in goes through `holds` (counted in tests: a narrowing keystroke looks only among the
        // last matches).
        #[cfg(test)]
        let mut searched = 0;
        let query = &self.filter.query;
        let has_query = query.is_active();
        let folded = &self.folded;
        let file_nodes = &self.file_nodes;
        let tree = &self.tree;
        let probe_files = (self.probe.peers_answered > 0 && !self.probe.files.is_empty()).then_some(self.probe.files.as_slice());
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut holds = |k: usize| {
            #[cfg(test)]
            {
                searched += 1;
            }
            let node = file_nodes[k];
            if only_avail
                && let Some(pf) = probe_files
                && let Some(idx) = tree.file_index(node)
                && pf.get(idx as usize).copied().is_some_and(|p| p < 100)
            {
                return false;
            }
            !has_query || query.matches_file(&folded[k], tree.node_length(node), tree.node_percent(node))
        };
        let matched: Vec<usize> = if narrowing {
            self.filter.matched.iter().copied().filter(|&k| holds(k)).collect()
        } else {
            (0..file_nodes.len()).filter(|&k| holds(k)).collect()
        };
        self.filter.matched = matched;
        self.filter.closed.clear();
        #[cfg(test)]
        {
            self.filter.searched = searched;
        }
        self.count_matches();
    }

    fn set_availability(&mut self, probe: AvailabilityProbeInfo) {
        if self.probe == probe {
            return;
        }
        self.probe = probe;
        if self.filter.only_available {
            self.rebuild_filter(None);
            self.relayout();
        }
        self.revision = next_revision();
    }

    fn toggle_available_only(&mut self) {
        self.filter.only_available = !self.filter.only_available;
        self.rebuild_filter(None);
        self.relayout();
        self.revision = next_revision();
    }

    /// Escape in the filter field: clears it (`true`); with nothing in it, nothing (`false`: Escape is Cancel then).
    fn filter_escape(&mut self) -> bool {
        if self.filter.text.is_empty() {
            return false;
        }
        self.set_filter("");
        true
    }

    fn count_matches(&mut self) {
        let n = self.tree.len();
        let (mut total, mut on) = (vec![0u32; n], vec![0u32; n]);
        for &k in &self.filter.matched {
            let node = self.file_nodes[k];
            total[node] = 1;
            on[node] = u32::from(self.tree.is_wanted(node));
        }
        for i in (1..n).rev() {
            let p = self.tree.parent(i);
            total[p] += total[i];
            on[p] += on[i];
        }
        self.filter.total = total;
        self.filter.on = on;
    }

    /// The last season (else the last group that is not Extras or loose files): "Latest season" ticks its files.
    fn latest_group(&self) -> Option<usize> {
        let regular = |k: ChoiceGroupKind| !matches!(k, ChoiceGroupKind::Extras | ChoiceGroupKind::Other);
        self.groups
            .iter()
            .rposition(|g| g.kind == ChoiceGroupKind::Season)
            .or_else(|| self.groups.iter().rposition(|g| regular(g.kind)))
    }

    /// Whether the pick `p` ticks the file node `node`. The picks follow the classification, not the folders: a
    /// season is ticked wherever its episodes sit.
    fn in_pick(&self, p: ChooserPick, node: usize, latest: Option<usize>) -> bool {
        let item = self.item_of(node);
        let group = item.map(|i| self.items[i].group);
        let extras = group.is_some_and(|g| self.groups[g].kind == ChoiceGroupKind::Extras);
        match p {
            ChooserPick::All => !extras,
            ChooserPick::Missing => !extras && !item.is_some_and(|i| self.items[i].in_library),
            ChooserPick::Latest => group.is_some() && group == latest,
        }
    }

    fn apply_pick(&mut self, p: ChooserPick) {
        let latest = self.latest_group();
        let changes: Vec<FilePriorityChange> = self
            .file_nodes
            .iter()
            .filter_map(|&n| {
                let index = self.tree.file_index(n)?;
                let on = self.in_pick(p, n, latest);
                (on != self.tree.is_wanted(n)).then_some(FilePriorityChange { index, priority: priority(on) })
            })
            .collect();
        self.apply(&changes);
        self.pick = Some(p);
        self.edited = true;
    }

    /// The pick whose ticks these are (the first, when two tick the same); none while nothing is ticked.
    fn matching_pick(&self) -> Option<ChooserPick> {
        if self.tree.counts(0).1 == 0 {
            return None;
        }
        let latest = self.latest_group();
        self.picks.iter().copied().find(|&p| self.file_nodes.iter().all(|&n| self.in_pick(p, n, latest) == self.tree.is_wanted(n)))
    }

    /// The whole torrent does not fit at its destination (the default ticks nothing then).
    fn too_big(&self) -> bool {
        self.written > self.free_space
    }

    fn file_flags(&self) -> Vec<bool> {
        let mut flags = vec![false; self.file_count as usize];
        for &n in &self.file_nodes {
            if self.tree.is_wanted(n)
                && let Some(flag) = self.tree.file_index(n).and_then(|i| flags.get_mut(i as usize))
            {
                *flag = true;
            }
        }
        flags
    }

    fn selected_bytes(&self) -> u64 {
        self.tree.wanted_length(0)
    }

    fn total_bytes(&self) -> u64 {
        self.tree.length(0)
    }

    /// "1 season", "3 episodes" or "1 season + 2 episodes": a fully ticked season (album, …) counts as the unit, the
    /// ticked items of a partly ticked one as theirs (an episode without its subtitles too), an item that stands alone
    /// as the unit; the Extras and loose files are not counted. "4 files" when ticks fall in no item. Empty when nothing
    /// is ticked.
    fn selection_phrase(&self) -> String {
        let (mut whole, mut parts) = (0usize, 0usize);
        // Per group: items fully ticked, items with anything ticked, items listed.
        let mut tally = vec![(0usize, 0usize, 0usize); self.groups.len()];
        for (i, it) in self.items.iter().enumerate() {
            let g = &self.groups[it.group];
            if g.kind == ChoiceGroupKind::Extras || it.listed == 0 {
                continue;
            }
            let on = self.item_on[i];
            if g.flat {
                whole += usize::from(on > 0 && g.kind != ChoiceGroupKind::Other);
                continue;
            }
            let t = &mut tally[it.group];
            t.0 += usize::from(it.is_full(on));
            t.1 += usize::from(on > 0);
            t.2 += 1;
        }
        for &(full, any, listed) in &tally {
            if any == 0 {
                continue;
            }
            if full == listed {
                whole += 1;
            } else {
                parts += any;
            }
        }
        let mut out = Vec::new();
        if whole > 0 {
            out.push(plural(whole, self.unit.0, self.unit.1));
        }
        if parts > 0 {
            out.push(plural(parts, self.child_unit.0, self.child_unit.1));
        }
        let ticked = self.tree.counts(0).1 as usize;
        if out.is_empty() && ticked > 0 {
            out.push(plural(ticked, "File", "Files"));
        }
        out.join(" + ")
    }

    fn cursor_row(&self) -> Option<usize> {
        let c = self.cursor?;
        self.visible.iter().position(|&(n, _)| n == c)
    }

    fn move_cursor(&mut self, delta: i32) {
        if self.visible.is_empty() {
            return;
        }
        let len = self.visible.len() as i64;
        let at = self.cursor_row().map_or(if delta > 0 { -1 } else { len }, |p| p as i64);
        let to = (at + i64::from(delta)).clamp(0, len - 1);
        self.cursor = Some(self.visible[to as usize].0);
        self.revision = next_revision();
    }

    /// Space: ticks the row under the cursor; with no cursor yet, the first row. A cursor on a row the filter hides
    /// moves to the first row shown and ticks nothing (Space must never tick a row the user did not point at).
    fn toggle_cursor(&mut self) {
        let Some(first) = self.visible.first().map(|&(n, _)| n) else { return };
        match (self.cursor, self.cursor_row()) {
            (_, Some(row)) => {
                let node = self.visible[row].0;
                self.toggle(node);
            }
            (Some(_), None) => {
                self.cursor = Some(first);
                self.revision = next_revision();
            }
            (None, None) => {
                self.cursor = Some(first);
                self.toggle(first);
            }
        }
    }

    /// The filter field holds text: it owns Return and Escape (Escape clears it first), so the buttons carry no keys.
    fn filter_owns_keys(&self) -> bool {
        !self.filter.text.is_empty()
    }

    /// The node of a row id (`None` for one this chooser does not have).
    fn node(&self, id: &str) -> Option<usize> {
        id.parse::<usize>().ok().filter(|&n| n > 0 && n < self.tree.len())
    }

    fn row(&self, node: usize, level: u32) -> ChooserRow {
        let check = self.check(node);
        let folder = self.tree.is_folder(node);
        let open = folder && self.is_open(node);
        let m = &self.marks[node];
        let check_help = match (folder && self.filter.active(), check == FileCheck::On) {
            (true, true) => "Skip the files that match",
            (true, false) => "Download the files that match",
            (false, on) => check_help(if on { FileCheck::On } else { FileCheck::Off }),
        };
        let avail_pct = (!folder).then(|| self.file_availability_pct(node)).flatten();
        let mut detail = m.detail.clone();
        if let Some(note) = avail_pct.and_then(crate::types::availability_label) {
            if detail.is_empty() {
                detail = note;
            } else {
                detail.push_str(" · ");
                detail.push_str(&note);
            }
        }
        ChooserRow {
            id: node.to_string(),
            level,
            indent: level.min(MAX_INDENT),
            title: self.tree.name(node).to_owned(),
            short_title: self.short_title(node),
            detail,
            size: display::bytes(self.tree.length(node)),
            badge: m.badge.map(Into::into),
            check,
            check_help: check_help.into(),
            check_value: check_value(check).into(),
            dimmed: (m.badge.is_some() && check == FileCheck::Off) || m.extras || (avail_pct == Some(0) && check == FileCheck::Off),
            foldable: folder,
            open,
            fold_help: if !folder { "" } else if open { "Hide the contents" } else { "Show the contents" }.into(),
            fold_label: if !folder { "" } else if open { "Collapse" } else { "Expand" }.into(),
            cursor: self.cursor == Some(node),
        }
    }

    fn short_title(&self, node: usize) -> String {
        if self.tree.is_folder(node) {
            return String::new();
        }
        let n = self.shared[self.tree.parent(node)] as usize;
        let name = self.tree.name(node);
        if n == 0 || n >= name.len() { String::new() } else { format!("…{}", &name[n..]) }
    }

    fn rows(&self, offset: u32, limit: u32) -> Vec<ChooserRow> {
        self.visible.iter().skip(offset as usize).take(limit as usize).map(|&(n, level)| self.row(n, level)).collect()
    }

    fn view(&self, has_source_file: bool, offset: u32, limit: u32) -> ChooserPage {
        let selected = self.selected_bytes();
        let total = self.total_bytes();
        let can_confirm = selected > 0;
        // Nothing ticked because the whole torrent does not fit (SPEC 7A.6) says so too.
        let too_big = selected == 0 && self.too_big();
        let not_enough_space = selected > self.free_space || too_big;
        let filtering = self.filter.active();
        let all = self.all_check();
        let phrase = self.selection_phrase();
        let mut rule_lines = Vec::new();
        if !self.rule_name.is_empty() || !self.destination.is_empty() {
            let line = |label: &str, value: &str, emphasized| ChooserLine { label: label.into(), value: value.into(), emphasized };
            if !self.rule_name.is_empty() {
                rule_lines.push(line("Rule ", &self.rule_name, true));
            }
            rule_lines.push(line("Saves to ", &self.destination, false));
            if !self.then_line.is_empty() {
                rule_lines.push(line("Then ", &self.then_line, false));
            }
        }
        let buttons = if self.awaiting {
            HeldActions {
                pause: Some(pause_action(WINDOW_PAUSE_HELP)),
                ..held(has_source_file, !self.filter_owns_keys(), Some((can_confirm, "Start downloading the ticked files".into())))
            }
        } else {
            let keys = |k: HeldKey| if self.filter_owns_keys() { Vec::new() } else { vec![k] };
            HeldActions {
                cancel: HeldAction { title: CANCEL.into(), help: "Close without changing anything".into(), enabled: true, keys: keys(HeldKey::Escape) },
                keep_file: None,
                start: Some(HeldAction { title: "Download".into(), help: "Download the files ticked now".into(), enabled: can_confirm, keys: keys(HeldKey::Return) }),
                pause: None,
            }
        };
        let mut open_groups: Vec<String> = self.open.iter().map(|&n| self.tree.name(n).to_owned()).collect();
        open_groups.sort();
        let row_count = self.visible.len() as u32;
        let rows_from = offset.min(row_count);
        let total_listed = self.file_nodes.len();
        let avail_listed = if self.probe.peers_answered > 0 && !self.probe.files.is_empty() {
            self.file_nodes.iter().filter(|&&n| self.node_available(n)).count()
        } else {
            total_listed
        };
        // Read-only probe is strictly for held (`AwaitingChoice`) torrents; running torrents already
        // report live per-file availability from their connected peers in the file list.
        let availability_check = (self.awaiting && total_listed > 0).then(|| match self.probe.state {
            AvailabilityProbeState::Idle => FileListButton {
                title: "Check Availability".into(),
                help: "Ask trackers and peers which files have peers without downloading anything".into(),
                enabled: true,
            },
            AvailabilityProbeState::Checking => FileListButton {
                title: if self.probe.peers_answered > 0 {
                    format!("Checking ({})…", self.probe.peers_answered)
                } else {
                    "Checking…".into()
                },
                help: "Checking peer availability without downloading anything".into(),
                enabled: false,
            },
            AvailabilityProbeState::Done => FileListButton {
                title: "Recheck".into(),
                help: "Check peer availability again without downloading anything".into(),
                enabled: true,
            },
        });
        let availability_note = match self.probe.state {
            AvailabilityProbeState::Idle => None,
            AvailabilityProbeState::Checking => {
                if self.probe.peers_answered > 0 {
                    let peers_word = plural(self.probe.peers_answered as usize, "peer", "peers");
                    Some(format!("{avail_listed} of {total_listed} available ({peers_word})…"))
                } else if self.probe.peers_tried > 0 {
                    Some(format!("Checking {}…", plural(self.probe.peers_tried as usize, "peer", "peers")))
                } else {
                    Some("Contacting trackers…".into())
                }
            }
            AvailabilityProbeState::Done => {
                if self.probe.peers_answered > 0 {
                    let peers_word = plural(self.probe.peers_answered as usize, "peer", "peers");
                    if avail_listed == total_listed {
                        Some(format!("All {} available ({peers_word})", plural(total_listed, "file", "files")))
                    } else {
                        Some(format!("{avail_listed} of {total_listed} files available ({peers_word})"))
                    }
                } else {
                    self.probe.note.clone()
                }
            }
        };
        let available_only = (self.filter.only_available
            || (self.probe.peers_answered > 0 && !self.probe.files.is_empty() && avail_listed < total_listed))
            .then(|| {
                if self.filter.only_available {
                    FileListButton {
                        title: "Show Unavailable".into(),
                        help: "Show files without all pieces on peers too".into(),
                        enabled: true,
                    }
                } else {
                    let unavail = total_listed.saturating_sub(avail_listed);
                    FileListButton {
                        title: "Available Only".into(),
                        help: format!("Hide {} without all pieces on peers", plural(unavail, "file", "files")),
                        enabled: true,
                    }
                }
            });
        ChooserPage {
            torrent_id: self.torrent_id.clone(),
            origin: self.origin.clone(),
            name: self.name.clone(),
            summary: self.summary.clone(),
            category: self.category,
            category_title: self.category_title.clone(),
            category_icon: self.category_icon.clone(),
            category_detail: self.category_detail.clone(),
            unsure: self.unsure,
            change_title: "Change".into(),
            change_help: "Change what kind of content this is".into(),
            categories: category_choices(self.category),
            rule_lines,
            notice: self.notice.clone(),
            picks: if self.picks.len() > 1 {
                self.picks
                    .iter()
                    .map(|&p| ChooserPickButton {
                        pick: p,
                        title: pick_title(p).into(),
                        help: format!("Use the {} preset for what to download", pick_title(p)),
                        selected: self.pick == Some(p),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            filter: (self.file_nodes.len() as u32 > FILTER_FROM || !self.filter.text.is_empty()).then(|| FileFilterField {
                placeholder: "Filter files".into(),
                text: self.filter.text.clone(),
                clear_help: "Clear the file filter".into(),
                clear_label: "Clear filter".into(),
            }),
            availability_check,
            availability_note,
            available_only,
            rows: self.rows(rows_from, limit),
            rows_from,
            row_count,
            empty: (filtering && self.visible.is_empty()).then(|| {
                if self.filter.query.is_active() { NO_MATCH } else { "No available files." }.into()
            }),
            cursor_row: self.cursor_row().map(|r| r as u32),
            all: ChooserAll {
                check: all,
                title: if all == FileCheck::On { "Select none" } else { "Select all" }.into(),
                help: match (filtering, all == FileCheck::On) {
                    (false, true) => "Untick every file",
                    (false, false) => "Tick every file",
                    (true, true) => "Untick every file that matches the filter",
                    (true, false) => "Tick every file that matches the filter",
                }
                .into(),
                check_help: check_help(all).into(),
                check_value: check_value(all).into(),
            },
            totals_line: format!(
                "{} · {} · {} free",
                if phrase.is_empty() { "Nothing selected".into() } else { phrase.to_lowercase() },
                display::bytes(selected),
                display::bytes(self.free_space)
            ),
            selected_line: format!("{} of {}", display::bytes(selected), display::bytes(total)),
            not_enough_space,
            space_warning: "Not enough space".into(),
            space_note: if too_big {
                format!(
                    "Not enough space for all of it ({} free, not counting the {} kept free): tick what to download",
                    display::bytes(self.free_space),
                    seedwell_engine::space::RESERVE_WORDS
                )
            } else {
                "Not enough space at the destination".into()
            },
            awaiting: self.awaiting,
            buttons,
            can_confirm,
            checked_count: self.tree.counts(0).1,
            open_groups,
            revision: self.revision,
        }
    }
}

fn check_help(c: FileCheck) -> &'static str {
    if c == FileCheck::On { "Skip this" } else { "Download this" }
}

fn check_value(c: FileCheck) -> &'static str {
    match c {
        FileCheck::On => "checked",
        FileCheck::Mixed => "partly checked",
        FileCheck::Off => "unchecked",
    }
}

/// One torrent's chooser: its folders and files, ticks, folds, filter and quick pick. Shared by every place that shows
/// it; every method takes its own lock. A host draws it from [`Chooser::page`] and [`Chooser::rows`], which cost the
/// rows they hand out, not the torrent's files: a tick, a fold or a key on 200 000 files answers in milliseconds.
#[derive(uniffi::Object)]
pub struct Chooser {
    state: Mutex<State>,
}

impl Chooser {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn with(info: &ChoiceInfo, origin: &str, home: Option<&str>) -> Arc<Chooser> {
        Arc::new(Chooser { state: Mutex::new(State::new(info, origin, home)) })
    }
}

#[uniffi::export]
impl Chooser {
    /// The chooser of `info` as the engine found it (its own preselection), headed `origin`. [`Choices`] makes the
    /// ones the app shows; this is for tests and snapshots.
    #[uniffi::constructor]
    pub fn new(info: ChoiceInfo, origin: String) -> Arc<Self> {
        Chooser::with(&info, &origin, home().as_deref())
    }

    /// The page with its first 500 rows (a host that draws every row it gets).
    pub fn view(&self, has_source_file: bool) -> ChooserPage {
        self.lock().view(has_source_file, 0, VIEW_ROWS)
    }

    /// The page with the rows `offset..offset + limit` (`limit` 0: none, the cheapest look at the rest of it).
    pub fn page(&self, has_source_file: bool, offset: u32, limit: u32) -> ChooserPage {
        self.lock().view(has_source_file, offset, limit)
    }

    /// The rows `offset..offset + limit` of the list as drawn now: a lazy list's window. Costs the rows asked for.
    pub fn rows(&self, offset: u32, limit: u32) -> Vec<ChooserRow> {
        self.lock().rows(offset, limit)
    }

    /// A click on a row's box or title: a folder ticks or unticks every file in it (while a filter is on, its
    /// matching files).
    pub fn toggle(&self, id: String) {
        let mut s = self.lock();
        if let Some(n) = s.node(&id) {
            s.cursor = Some(n);
            s.toggle(n);
        }
    }

    /// A folder's chevron: shows or hides what is in it. The ticks never change.
    pub fn toggle_folded(&self, id: String) {
        let mut s = self.lock();
        if let Some(n) = s.node(&id) {
            s.cursor = Some(n);
            s.toggle_folded(n);
        }
    }

    /// Every folder open (QA).
    pub fn open_all(&self) {
        let mut s = self.lock();
        s.open = (1..s.tree.len()).filter(|&n| s.tree.is_folder(n)).collect();
        s.relayout();
        s.revision = next_revision();
    }

    pub fn apply_pick(&self, pick: ChooserPick) {
        self.lock().apply_pick(pick);
    }

    /// "Select all / none": everything ticked turns into nothing ticked, anything else into everything (while a
    /// filter is on, of the matching files).
    pub fn toggle_all(&self) {
        let mut s = self.lock();
        let on = s.all_check() != FileCheck::On;
        s.set_all(on);
    }

    pub fn select_all(&self, on: bool) {
        self.lock().set_all(on);
    }

    /// The filter field: what it holds now. The list shows the files whose name or path (below the list's top)
    /// holds it, case and accents aside ("cafe" finds "Café"), with their folders open; "Select all / none" and a
    /// folder's box then act on those files only. An empty text brings the folds back as they were. Fast on 200 000
    /// files (a longer text looks only among the last matches): the host calls it on every keystroke.
    pub fn set_filter(&self, text: String) {
        self.lock().set_filter(&text);
    }

    /// Escape in the filter field: clears it and says so (`true`); with nothing in it `false`, and Escape is Cancel.
    pub fn filter_escape(&self) -> bool {
        self.lock().filter_escape()
    }

    /// Updates this chooser with the latest read-only peer availability probe (`Core::probe_availability` /
    /// `Core::availability_probe`).
    pub fn set_availability(&self, probe: AvailabilityProbeInfo) {
        self.lock().set_availability(probe);
    }

    /// Toggles showing only files whose pieces are 100% available according to the latest availability probe.
    pub fn toggle_available_only(&self) {
        self.lock().toggle_available_only();
    }

    /// ↑ (-1) and ↓ (1) in the checklist.
    pub fn move_cursor(&self, delta: i32) {
        self.lock().move_cursor(delta);
    }

    /// Space in the checklist: ticks or unticks the row under the cursor (the first one when there is none).
    pub fn toggle_cursor(&self) {
        self.lock().toggle_cursor();
    }

    /// The row whose title holds `text` (case aside), an exact title first (QA's stand-ins for clicks).
    pub fn find_row(&self, text: String) -> Option<String> {
        let s = self.lock();
        let t = text.to_lowercase();
        let named = |exact: bool| {
            (1..s.tree.len()).find(|&n| {
                let name = s.tree.name(n).to_lowercase();
                if exact { name == t } else { name.contains(&t) }
            })
        };
        named(true).or_else(|| named(false)).map(|n| n.to_string())
    }

    /// What Start sends: one flag per torrent file, the ticked files.
    pub fn file_flags(&self) -> Vec<bool> {
        self.lock().file_flags()
    }

    /// The filter field holds text: it owns Return and Escape, and the buttons that show this chooser carry no keys.
    pub fn filter_owns_keys(&self) -> bool {
        self.lock().filter_owns_keys()
    }

    /// How many files the list holds (padding aside): a list of one has nothing to choose.
    pub fn file_count(&self) -> u32 {
        self.lock().file_nodes.len() as u32
    }

    /// Bytes of the ticked files.
    pub fn selected_bytes(&self) -> u64 {
        self.lock().selected_bytes()
    }

    pub fn total_bytes(&self) -> u64 {
        self.lock().total_bytes()
    }

    pub fn awaiting(&self) -> bool {
        self.lock().awaiting
    }

    pub fn category(&self) -> Category {
        self.lock().category
    }

    /// Where the files go, as the header and the notifier show it ("~/Media/TV/Show"); `None` when the plan names
    /// no folder of its own.
    pub fn destination(&self) -> Option<String> {
        let s = self.lock();
        (!s.destination.starts_with("the ")).then(|| s.destination.clone())
    }
}

// MARK: The choosers of the app

/// What [`Choices`] needs of the core (a stand-in in tests).
pub(crate) trait ChoiceSource: Send + Sync {
    fn load(&self, id: &str, reopen: bool) -> Result<ChoiceInfo, CoreError>;
    fn confirm(&self, id: &str, files: &[bool]) -> Result<(), CoreError>;
    fn cancel(&self, id: &str, keep_file: bool) -> Option<CancelNote>;
    fn has_source(&self, id: &str) -> bool;
    fn set_category(&self, id: &str, category: Category);
}

impl ChoiceSource for Core {
    fn load(&self, id: &str, reopen: bool) -> Result<ChoiceInfo, CoreError> {
        self.choice(id.into(), reopen)
    }
    fn confirm(&self, id: &str, files: &[bool]) -> Result<(), CoreError> {
        self.confirm_choice(id.into(), files.to_vec())
    }
    fn cancel(&self, id: &str, keep_file: bool) -> Option<CancelNote> {
        self.cancel_held(id.into(), keep_file)
    }
    fn has_source(&self, id: &str) -> bool {
        self.has_held_source_file(id.into())
    }
    fn set_category(&self, id: &str, category: Category) {
        Core::set_category(self, vec![id.into()], category);
    }
}

/// Frees choosers on a thread of their own: the last reference to a big one (a tree of 200 000 files) takes a while to
/// free, and the host's UI thread must not.
fn drop_apart(gone: Vec<Arc<Chooser>>) {
    if !gone.is_empty() {
        let _ = std::thread::Builder::new().name("seedwell-free".into()).spawn(move || drop(gone));
    }
}

/// How long a look at a held torrent's `.torrent` file stays good (the notifier asks every second).
const SOURCE_FRESH: Duration = Duration::from_secs(2);

/// The one [`Chooser`] per torrent that the notifier, the chooser window and the list under a held row share (SPEC
/// 7A.6): ticks made in one show in the others, and Start or Cancel in any of them resolves the torrent for all.
#[derive(uniffi::Object)]
pub struct Choices {
    source: Arc<dyn ChoiceSource>,
    home: Option<String>,
    models: Mutex<HashMap<String, Arc<Chooser>>>,
    /// Choosers being read from the engine and built (by torrent and `reopen`), both on a thread of their own: a host
    /// draws them on its UI thread, which never waits for a busy engine nor for the tree of 200 000 files.
    loads: Polled<(String, bool), Result<Arc<Chooser>, CoreError>>,
    /// Whether a held torrent's `.torrent` file is still there (a look at a disk that may be slow or gone).
    sources: Polled<String, bool>,
}

impl Choices {
    pub(crate) fn with(source: Arc<dyn ChoiceSource>, home: Option<String>) -> Arc<Choices> {
        Arc::new(Choices {
            source,
            home,
            models: Mutex::new(HashMap::new()),
            loads: Polled::new(Duration::ZERO),
            sources: Polled::new(SOURCE_FRESH),
        })
    }

    fn models(&self) -> MutexGuard<'_, HashMap<String, Arc<Chooser>>> {
        self.models.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn origin(awaiting: bool) -> &'static str {
        if awaiting { "Choose what to download" } else { "Choose files" }
    }

    /// The chooser `info` describes: a held torrent starts with everything but the Extras ticked
    /// (`choice_default_files`), or nothing when it does not fit.
    fn make(info: &ChoiceInfo, home: Option<&str>) -> Arc<Chooser> {
        let c = Chooser::with(info, Self::origin(info.awaiting), home);
        if info.awaiting {
            let mut s = c.lock();
            s.tick_files(&choice_default_files(info));
            s.edited = false;
        }
        c
    }

    /// Keeps `c` as the shared chooser of `id` (one made meanwhile wins, and `c` goes away off this thread).
    fn keep(&self, id: String, c: Arc<Chooser>) -> Arc<Chooser> {
        let mut models = self.models();
        if let Some(had) = models.get(&id) {
            let had = had.clone();
            drop(models);
            drop_apart(vec![c]);
            return had;
        }
        models.insert(id, c.clone());
        c
    }

    /// The shared chooser of `id`, loaded from the core on this thread when there is none yet. A load under way
    /// already (the notifier's) is waited for, not made twice: two builds of a 200 000-file tree cost twice, and the
    /// one thrown away would be freed on whatever thread lost.
    pub(crate) fn load_now(&self, id: &str, reopen: bool) -> Result<Arc<Chooser>, CoreError> {
        if let Some(c) = self.loaded(id.to_string()) {
            return Ok(c);
        }
        let key = (id.to_string(), reopen);
        let (src, i, home) = (self.source.clone(), id.to_string(), self.home.clone());
        let read = self.loads.wait_for(key.clone(), move || src.load(&i, reopen).map(|info| Self::make(&info, home.as_deref())));
        self.loads.forget(&key);
        let c = read.ok_or_else(|| CoreError::NotFound { id: id.into() })??;
        Ok(self.keep(id.to_string(), c))
    }

    /// Start: the ticks go to the engine and the torrent starts through the normal path (no countdown). The chooser is
    /// forgotten: the host closes what shows it.
    pub fn confirm(&self, id: String) -> Result<(), CoreError> {
        // Start before any list showed it (a row's Start, the menu's): the default ticks, as the list would show them.
        let c = match self.loaded(id.clone()) {
            Some(c) => c,
            None => self.load_now(&id, false)?,
        };
        // Nothing ticked because the torrent does not fit (its default): say why rather than the engine's "nothing is
        // selected".
        let (nothing, too_big, free) = {
            let s = c.lock();
            (s.tree.counts(0).1 == 0, s.too_big(), s.free_space)
        };
        if nothing && too_big {
            return Err(CoreError::Failed { message: seedwell_engine::not_enough_space_text(free) });
        }
        self.source.confirm(&id, &c.file_flags())?;
        let gone = self.models().remove(&id);
        drop_apart(gone.into_iter().collect());
        Ok(())
    }

    /// Cancel: the held torrent is removed and its `.torrent` file goes to the Trash unless `keep_file` (Shift).
    /// The note to show quietly when the file could not be moved.
    pub fn cancel(&self, id: String, keep_file: bool) -> Option<CancelNote> {
        let note = self.source.cancel(&id, keep_file);
        self.models().remove(&id);
        note
    }

    /// The category pill's menu and the chooser's Change: the engine plans the torrent again and the shared chooser
    /// is rebuilt in place (new place, rule, structure, picks). A torrent that waits keeps the user's ticks where the
    /// same files are still there; one nobody touched gets the default again. Choosing the current category does
    /// nothing.
    pub fn change_category(&self, id: String, category: Category) {
        let Some(c) = self.loaded(id.clone()) else { return self.source.set_category(&id, category) };
        // (The ticks are read only when the user changed them: a pass over every file, under the lock.)
        let (edited, awaiting, origin) = {
            let s = c.lock();
            if s.category == category {
                return;
            }
            (s.edited.then(|| s.file_flags()), s.awaiting, s.origin.clone())
        };
        self.source.set_category(&id, category);
        let Ok(info) = self.source.load(&id, !awaiting) else { return };
        let mut fresh = State::new(&info, &origin, self.home.as_deref());
        if info.awaiting {
            // Ticks the user never touched get the new plan's default (its free space too); touched ones stay.
            if let Some(before) = &edited {
                fresh.tick_files(before);
                fresh.edited = true;
            } else {
                fresh.tick_files(&choice_default_files(&info));
            }
        }
        // The same files make the same tree: the folds, the cursor and the filter stay. Read under a short lock, the
        // new state made (its filter read again) without it: the host's looks never wait for 200 000 paths.
        let (len, open, cursor, text, probe, only_available) = {
            let s = c.lock();
            (s.tree.len(), s.open.clone(), s.cursor, s.filter.text.clone(), s.probe.clone(), s.filter.only_available)
        };
        // Availability is indexed by torrent file index (independent of category/tree layout), so
        // always preserve it across category changes.
        fresh.probe = probe;
        fresh.filter.only_available = only_available;
        if fresh.tree.len() == len {
            fresh.open = open;
            fresh.cursor = cursor;
            fresh.set_filter(&text);
            if only_available && !fresh.filter.query.is_active() {
                fresh.rebuild_filter(None);
            }
            fresh.relayout();
        } else if only_available {
            fresh.rebuild_filter(None);
            fresh.relayout();
        }
        fresh.revision = next_revision();
        let old = std::mem::replace(&mut *c.lock(), fresh);
        // The old tree is freed off this thread, without the lock.
        let _ = std::thread::Builder::new().name("seedwell-free".into()).spawn(move || drop(old));
    }
}

#[uniffi::export]
impl Choices {
    #[uniffi::constructor]
    pub fn new(core: Arc<Core>) -> Arc<Self> {
        Choices::with(core, home())
    }

    /// Choosers of [`chooser_sample`] for every torrent, reaching no engine (snapshots and design work).
    #[uniffi::constructor]
    pub fn sample() -> Arc<Self> {
        Choices::with(Arc::new(SampleSource), home())
    }

    /// The shared chooser of `id`, loaded from the core the first time. `reopen` is for a running torrent (Get Info ▸
    /// Files); a held one is asked as it is. A held torrent starts with everything but the Extras ticked
    /// (`choice_default_files`): the list shows exactly what Start does. `None` while the core cannot say (yet): the
    /// engine is asked on a thread of its own and waited for a few milliseconds at most; a later call has it.
    pub fn chooser(&self, id: String, reopen: bool) -> Option<Arc<Chooser>> {
        if let Some(c) = self.models().get(&id) {
            return Some(c.clone());
        }
        let key = (id.clone(), reopen);
        let read = match self.loads.kept(&key) {
            Some(r) => Some(r),
            None => {
                let (src, i, home) = (self.source.clone(), id.clone(), self.home.clone());
                self.loads.get(key.clone(), UI_WAIT, move || src.load(&i, reopen).map(|info| Self::make(&info, home.as_deref())))
            }
        };
        // A read is used once: the next chooser of this torrent is read again.
        self.loads.forget(&key);
        let c = read?.ok()?;
        Some(self.keep(id, c))
    }

    /// The shared chooser of `id`, loaded from the core when it is not yet: the FFI's `load`, which waits for the engine
    /// off the caller's thread (a chooser window about to open). `None` when the core cannot say.
    #[uniffi::method(name = "load")]
    pub async fn load_async(self: Arc<Self>, id: String, reopen: bool) -> Option<Arc<Chooser>> {
        crate::calls::apart(move || self.load_now(&id, reopen).ok()).await
    }

    /// Whether Cancel would move a `.torrent` file to the Trash, looked at now off the caller's thread (the FFI's
    /// `has_source_file`; `has_source` answers at once with what was last seen).
    #[uniffi::method(name = "has_source_file")]
    pub async fn has_source_file_async(self: Arc<Self>, id: String) -> bool {
        crate::calls::apart(move || {
            let (src, i) = (self.source.clone(), id.clone());
            self.sources.wait_for(id, move || src.has_source(&i)).unwrap_or(false)
        })
        .await
    }

    /// The chooser of `id` when one is loaded (never loads).
    pub fn loaded(&self, id: String) -> Option<Arc<Chooser>> {
        self.models().get(&id).cloned()
    }

    /// Torrents with a chooser loaded, in order.
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.models().keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Cancel would move a `.torrent` file to the Trash (so Shift has something to keep). Looked at off the caller's
    /// thread, waited for a few milliseconds at most; `false` until the first look is done.
    pub fn has_source(&self, id: String) -> bool {
        let (src, i) = (self.source.clone(), id.clone());
        self.sources.get(id, UI_WAIT, move || src.has_source(&i)).unwrap_or(false)
    }

    /// Start (the FFI's `confirm`, off the caller's thread).
    #[uniffi::method(name = "confirm")]
    pub async fn confirm_async(self: Arc<Self>, id: String) -> Result<(), CoreError> {
        crate::calls::apart(move || self.confirm(id)).await
    }

    /// Cancel (the FFI's `cancel`, off the caller's thread).
    #[uniffi::method(name = "cancel")]
    pub async fn cancel_async(self: Arc<Self>, id: String, keep_file: bool) -> Option<CancelNote> {
        crate::calls::apart(move || self.cancel(id, keep_file)).await
    }

    /// A category change (the FFI's `change_category`, off the caller's thread).
    #[uniffi::method(name = "change_category")]
    pub async fn change_category_async(self: Arc<Self>, id: String, category: Category) {
        crate::calls::apart(move || self.change_category(id, category)).await
    }

    /// Forgets the chooser of `id` (a running torrent's Files… window closed). Freed off the caller's thread.
    pub fn forget(&self, id: String) {
        let gone = self.models().remove(&id);
        drop_apart(gone.into_iter().collect());
    }

    /// Forgets the choosers of torrents that are not in `ids` (those no longer waiting). Freed off the caller's thread
    /// (the host's UI thread calls it on every look of the notifier; a tree of 200 000 files takes long to free).
    pub fn prune(&self, ids: Vec<String>) {
        let keep: HashSet<String> = ids.into_iter().collect();
        let mut gone = Vec::new();
        self.models().retain(|id, c| {
            let stays = keep.contains(id);
            if !stays {
                gone.push(c.clone());
            }
            stays
        });
        drop_apart(gone);
    }
}

// MARK: The sample

/// A season pack for snapshots and design work: seasons 1 and 2 in the library, 3 to 5 to choose, and Extras.
#[uniffi::export]
pub fn chooser_sample() -> ChoiceInfo {
    let season = |n: u32, eps: u32, gb: f64, library: bool| ChoiceGroupInfo {
        label: format!("Season {n}"),
        kind: ChoiceGroupKind::Season,
        items: (1..=eps)
            .map(|e| ChoiceItemInfo {
                label: format!("S{n:02}E{e:02}"),
                bytes: (gb * 1e9 / f64::from(eps)) as u64,
                files: vec![n * 100 + e],
                selected: !library,
                in_library: library,
                other_quality: false,
                quality: (e == 1).then(|| "1080p WEB-DL".into()),
                this_mac: false,
            })
            .collect(),
    };
    let extra = |label: &str, bytes: u64, file: u32| ChoiceItemInfo {
        label: label.into(),
        bytes,
        files: vec![file],
        selected: false,
        in_library: false,
        other_quality: false,
        quality: None,
        this_mac: false,
    };
    // The torrent's own folders: a folder per season and the extras in one of their own. Indices that are no file of
    // the pack stand for padding (never listed).
    let groups = vec![
        season(1, 10, 41.2, true),
        season(2, 10, 42.0, true),
        season(3, 10, 43.1, false),
        season(4, 10, 42.7, false),
        season(5, 8, 40.5, false),
        ChoiceGroupInfo {
            label: "Extras".into(),
            kind: ChoiceGroupKind::Extras,
            items: vec![extra("Featurettes", 2_000_000_000, 900), extra("Sample", 100_000_000, 901)],
        },
    ];
    let mut files: Vec<ChoiceFileInfo> = (0..902).map(|_| ChoiceFileInfo { path: String::new(), bytes: 0, padding: true }).collect();
    for (g, i) in groups.iter().flat_map(|g| g.items.iter().map(move |i| (g, i))) {
        let path = match g.kind {
            ChoiceGroupKind::Extras => format!("Extras/Fallen.Kingdom.{}.mkv", i.label),
            _ => format!("{}/Fallen.Kingdom.{}.1080p.WEB-DL.x264.mkv", g.label, i.label),
        };
        files[i.files[0] as usize] = ChoiceFileInfo { path, bytes: i.bytes, padding: false };
    }
    ChoiceInfo {
        id: "sample".into(),
        name: "Fallen.Kingdom.Complete.Series.S01-S05.1080p.WEB-DL.x264".into(),
        display_name: "Fallen Kingdom".into(),
        tracker: "tracker-y.net".into(),
        awaiting: true,
        reasons: vec!["Seasons 1 and 2 are already in ~/Media/TV/Fallen Kingdom, so they are not selected.".into()],
        unsure: false,
        structure: "tv".into(),
        groups,
        files,
        file_count: 902,
        total_bytes: 211_600_000_000,
        selected_bytes: 126_300_000_000,
        free_bytes: Some(412_000_000_000),
        destination: Some("~/Media/TV/Fallen Kingdom".into()),
        category: Category::Tv,
        confidence: 0.98,
        library_checked: true,
        rule_name: "Y – seed to 1.0".into(),
        then_text: "seeds until ratio 1.0".into(),
        summary_text: String::new(),
        content: None,
    }
}

#[cfg(test)]
#[path = "chooser_tests.rs"]
pub(crate) mod tests;

/// The sample's choosers (snapshots, design work): every torrent is [`chooser_sample`], `sample` has a `.torrent` file
/// to keep, and nothing reaches an engine.
struct SampleSource;

impl ChoiceSource for SampleSource {
    fn load(&self, id: &str, _reopen: bool) -> Result<ChoiceInfo, CoreError> {
        Ok(ChoiceInfo { id: id.into(), ..chooser_sample() })
    }
    fn confirm(&self, _id: &str, _files: &[bool]) -> Result<(), CoreError> {
        Ok(())
    }
    fn cancel(&self, _id: &str, _keep_file: bool) -> Option<CancelNote> {
        None
    }
    fn has_source(&self, id: &str) -> bool {
        id == "sample"
    }
    fn set_category(&self, _id: &str, _category: Category) {}
}
